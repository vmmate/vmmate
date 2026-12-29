//! Monomorphic inline caches for indirect CALL and JMP (FF /2, FF /4;
//! x86-emulator.md 10.48). `Config::ic_calls` and `Config::ic_jumps`, `VMMATE_X86_IC=1`.
//!
//! A site loads its literal (a guest address, in the data words at its block's end) with one
//! LDR (literal), compares it with the target and, on a match, branches with a B or BL (a link
//! slot) into the target's translation: no hash, no table load, no indirect branch. A call keeps
//! the return ring's entry and the host's return stack paired, as a direct call does: the ring's
//! continuation is the word after the BL. A miss runs the site's own table probe out of line,
//! the same code as without the cache (its own BLR or BR, so a polymorphic site keeps its own
//! prediction), and leaves to the shared indirect stub when the table misses too.
//!
//! The literal starts [`EMPTY`]. A miss whose probe found the target in the table while the
//! literal is empty leaves through the slot's stub as a link request (x16 = the target), and
//! [`Jit::ic_fill`] writes the target into the literal, then links the slot like any other: the
//! first translated target a site meets is the one it keeps (no refill, so a polymorphic site
//! does not thrash). The slot's stub is the same request: a hit whose slot is not linked (the
//! target's translation was dropped, which restored the slot through `incoming`, or not linked
//! yet) asks again and is linked to the new translation; the literal keeps its target.
//!
//! Exactness: a hit runs the translation of the address the literal holds, which is the target
//! (the compare), through a slot that is either unlinked (a link request) or linked to a
//! translation of that address: the literal is written before the slot is patched, and only from
//! [`EMPTY`], so a linked slot always has its target in the literal; drops undo links as for
//! direct slots. A target that is no translated block (ARM64EC code, an exit) gives the cache up
//! at once ([`OFF`]), one that has no translation [`TRIES`] times in a row too.

use std::sync::atomic::{AtomicI32, AtomicU32, AtomicU64, Ordering::Relaxed};

use super::a64::{Asm, ZR};
use super::{Jit, T1, cache};

/// Transient one-shot recompile hint set only during `Jit::maybe_ic_inline`.
#[derive(Clone, Copy)]
pub(crate) enum IcInlHint {
    /// Guarded monomorphic-IC leaf inline (`Config::ic_callinl`).
    Leaf {
        call_rip: u64,
        target: u64,
        deopt_slot: Option<u32>,
    },
    /// Guarded i386 direct native call (`Config::direct_native` + `Config::ic_callinl`):
    /// an IC fill observed a bound native `target`, optionally retaining the prior direct guard
    /// `primary` recovered from the caller block's bounds.
    Native {
        call_rip: u64,
        primary: Option<u64>,
        target: u64,
    },
}

/// An inline cache that holds no target yet: bit 63, which a site tests with one TBNZ. No
/// translated block has such an address (x64 user space is below 2^47, i386 below 2^32).
pub(crate) const EMPTY: u64 = 1 << 63;
/// An inline cache given up: bit 62, an address no block has and not [`EMPTY`].
pub(crate) const OFF: u64 = 1 << 62;
/// Fills in a row that found no translation of the target before the cache is given up.
pub(crate) const TRIES: u8 = 4;
/// Leaky-bucket miss debit for `Config::ic_callinl_deopt`: each guard miss adds `DEOPT_MISS_WEIGHT`
/// to `data::IC_DEOPT[slot]`, each hit on a thread with that slot's miss bit set subtracts `1`
/// (clamped at `0`), and deopt fires once `debt >= DEOPT_MISS_WEIGHT * N`. Keeps `>= 16/17`
/// (~94.1 %) hit-rate sites inlined forever while deopting 50 %/80 %/100 % polymorphic sites
/// (and a pure 100 % miss streak at exact threshold `N`).
pub(crate) const DEOPT_MISS_WEIGHT: u32 = 16;

/// `Config::count_ind`: inline table probes executed (indirect calls and jumps, native entries).
pub static PROBES: AtomicU64 = AtomicU64::new(0);
/// ... entries into the shared indirect stub (return-ring misses, table misses).
pub static STUB_PROBES: AtomicU64 = AtomicU64::new(0);
/// ... the shared indirect stub's hit-index probes that found the target (`Config::ind_probe`).
pub static STUB_INDEX_HITS: AtomicU64 = AtomicU64::new(0);
/// ... inline-cache hits.
pub static HITS: AtomicU64 = AtomicU64::new(0);
/// ... return-ring pushes (tier-1 CALLs) and pops (tier-1 RETs), beside `jit::RING_WRAPS`.
pub static RING_PUSHES: AtomicU64 = AtomicU64::new(0);
/// ...
pub static RING_POPS: AtomicU64 = AtomicU64::new(0);

/// `Config::count_ind`: add one to `c` ([`COUNT_WORDS`] words; x17 and T1 clobbered, NZCV
/// kept). The address is an immediate: blocks of this mode are never saved by the persistent
/// cache.
pub(crate) fn count(a: &mut Asm, c: &'static AtomicU64) {
    a.mov_imm_fixed(T1, c as *const AtomicU64 as u64);
    a.movz(true, 17, 1, 0);
    a.ldopal(8, 0, 17, ZR, T1);
}

/// Words [`count`] emits.
pub(crate) const COUNT_WORDS: usize = 6;

impl Jit {
    /// The address of the literal (and optional `Config::ic_miss_trim` `b chk` skip word) of the
    /// inline cache whose link slot is at `slot`, if it is one.
    pub(super) fn ic_at(&self, slot: usize) -> Option<(usize, Option<usize>)> {
        if !(self.cfg.ic_calls || self.cfg.ic_jumps) {
            return None;
        }
        let (&host, g) = self.by_host.range(..=slot).next_back()?;
        let b = self.blocks.get(g)?;
        let lit = b
            .ics
            .iter()
            .find(|s| host + s.0 as usize == slot)
            .map(|s| host + s.1 as usize)?;
        let skip = b
            .ic_skips
            .iter()
            .find(|s| host + s.0 as usize == slot)
            .map(|s| host + s.1 as usize);
        Some((lit, skip))
    }

    /// A link request from the inline cache with link slot `slot`, literal `lit`, and optional
    /// trimmed-miss skip word `skip`, for the guest `target` its code compared (exits of code
    /// entered at `epoch`): fill an empty cache with the target, link the slot of a cache that
    /// holds it, give up a cache whose target is no translated block. Under `Config::ic_callinl`,
    /// a freshly filled monomorphic call site to a short leaf triggers a one-shot guarded-inline
    /// recompile of the caller block. Under the lock, like [`Jit::link`].
    pub(super) fn ic_fill(
        &mut self,
        slot: usize,
        lit: usize,
        skip: Option<usize>,
        target: u64,
        epoch: u64,
    ) {
        if epoch != self.epoch || !self.cfg.link {
            return;
        }
        // SAFETY: an aligned data word of a live block in our cache (Out::ics; the epoch is
        // the one the code was entered at).
        let cur = unsafe { AtomicU64::from_ptr(lit as *mut u64) }.load(Relaxed);
        if cur != EMPTY && cur != target {
            return;
        }
        let exit = self.is_exit(target);
        let th = if exit {
            None
        } else {
            self.blocks.get(&target).map(|b| b.host)
        };
        let Some(th) = th else {
            let n = self.ic_tries.entry(slot as u64).or_insert(0);
            *n += 1;
            if exit || *n >= TRIES {
                self.ic_tries.remove(&(slot as u64));
                if let Some(c) = self.cache_at(lit) {
                    c.write_u64(lit, OFF);
                    // Patch `b chk` -> `NOP` (both B and NOP are ARM ARM B2.2.5-safe
                    // for concurrent modification) after writing OFF.
                    if let Some(sk) = skip {
                        c.write(sk, &[super::a64::NOP]);
                    }
                }
                self.stats.ic_off += 1;
            }
            return;
        };
        self.ic_tries.remove(&(slot as u64));
        // SAFETY: `slot` is an aligned 4-byte instruction in our live cache.
        let is_bl =
            super::a64::is_bl(unsafe { AtomicU32::from_ptr(slot as *mut u32) }.load(Relaxed));
        {
            let _w = cache::WriteWindow::open();
            if cur == EMPTY {
                // (before the slot: a linked slot always has its target in the literal)
                let Some(c) = self.cache_at(lit) else {
                    return;
                };
                c.write_u64(lit, target);
                // Patch `b chk` -> `NOP` (B -> NOP is ARM ARM B2.2.5-safe) after
                // publishing the target literal.
                if let Some(sk) = skip {
                    c.write(sk, &[super::a64::NOP]);
                }
                self.stats.ic_fills += 1;
            }
            self.patch_slot(slot, target, th);
        }
        if cur == EMPTY && is_bl && self.cfg.ic_callinl {
            self.maybe_ic_inline(slot, target);
        }
    }

    /// `Config::ic_callinl`: on the first fill of a monomorphic indirect call site
    /// whose target is a short leaf, recompile the non-unit caller block once with guarded leaf
    /// inlining (reusing `inl_leaf`). Units and tier 2 are untouched and continue to see the
    /// original callee from guest bytes.
    fn maybe_ic_inline(&mut self, slot: usize, target: u64) {
        if !self.cfg.ic_callinl
            || !self.cfg.ic_calls
            || !self.cfg.link
            || self.cfg.single_step
            || self.cfg.interp_only
            || self.tc_verify.is_some()
            || self.cache.remaining() < (16 << 20)
        {
            return;
        }
        let Some((&caller_host, &caller_rip)) = self.by_host.range(..=slot).next_back() else {
            return;
        };
        if caller_rip & super::tier2::T1_HEAD != 0
            || caller_rip == target
            || self.ic_inl_tried.contains(&caller_rip)
        {
            return;
        }
        let i386_direct = self.cfg.bits32 && self.cfg.direct_native;
        let Some((call_rip, caller_span, primary)) = self.blocks.get(&caller_rip).and_then(|b| {
            if b.unit || b.region || b.host != caller_host || slot >= b.host + b.host_len {
                return None;
            }
            let off = (slot - b.host) as u32;
            let idx = b.bounds.iter().rposition(|&(o, _)| o <= off)?;
            let call_rip = b.bounds[idx].1;
            // If this IC sits on the mismatch path of an existing i386 direct native call
            // (`direct_call_body`), `b.bounds` holds `[..., call_rip, primary, ..., call_rip]`
            // around the guarded native arm, and `b.deps` contains `primary`.
            let primary = if i386_direct {
                let mut end = idx;
                while end > 0 && b.bounds[end - 1].1 == call_rip {
                    end -= 1;
                }
                b.bounds[..end]
                    .iter()
                    .rposition(|&(_, g)| g == call_rip)
                    .and_then(|start| b.bounds.get(start + 1).map(|&(_, g)| g))
                    .filter(|&p| p != call_rip && p != target && b.deps.contains(&p))
            } else {
                None
            };
            Some((call_rip, (b.guest_lo, b.guest_end), primary))
        }) else {
            return;
        };
        if self.ic_inl_refused.contains(&call_rip) {
            return;
        }
        let native_ok = i386_direct && super::translate::can_ic_direct_native(self, target);
        if native_ok
            && (super::probe::any()
                || self.native_at(caller_rip).is_some()
                || super::translate::must_check(self, caller_rip))
        {
            return;
        }
        let hint_primary = if native_ok {
            primary.filter(|&p| super::translate::can_ic_direct_native(self, p))
        } else {
            if primary.is_some() {
                // Keep the existing direct native primary + freshly filled IC for an unbound target.
                return;
            }
            let Some(tb_ok) = self.blocks.get(&target).map(|tb| {
                !tb.unit
                    && !tb.loops
                    && tb.ics.is_empty()
                    && tb.bounds.len() <= self.cfg.call_inline_max as usize
            }) else {
                return;
            };
            if !tb_ok || !super::translate::can_ic_inline_leaf(self, target, caller_span) {
                return;
            }
            None
        };
        self.ic_inl_tried.insert(caller_rip);
        // Slots are capped at `data::IC_DEOPT_SLOTS` (4096) for the lifetime of the `Jit` (never
        // recycled across cache replacements, so retired blocks and in-flight `IC_DEOPT` exits
        // cannot alias live slots); once saturated, further guarded inlines run with `None`.
        // Guarded direct native promotions do not use leaf deopt slots.
        let deopt_slot = if !native_ok
            && self.cfg.ic_callinl_deopt > 0
            && self.ic_deopt_meta.len() < super::data::IC_DEOPT_SLOTS as usize
        {
            let s = self.ic_deopt_meta.len() as u32;
            self.ic_deopt_meta.push((caller_rip, call_rip, 0));
            // Leaky-bucket miss debt starts at 0 (healthy).
            self.ic_deopt_counter(s).store(0, Relaxed);
            Some(s)
        } else {
            None
        };
        // Keep normal drop semantics (kick when `b.loops` is true) so any thread spinning in the
        // old caller reaches a safe point and observes subsequent SMC writes.
        self.drop_blocks(vec![caller_rip]);
        self.clear_memos();
        // Reset hint (and pop an unused deopt slot if `compile_inner` fails, unwinds, or
        // publishes without inlining this site; `os_unfair_lock` does not poison).
        struct ClearIcHint<'a> {
            jit: &'a mut Jit,
            slot: Option<u32>,
        }
        impl Drop for ClearIcHint<'_> {
            fn drop(&mut self) {
                self.jit.ic_inl_hint = None;
                if let Some(s) = self.slot
                    && self.jit.ic_deopt_meta.len() == s as usize + 1
                    && self.jit.ic_deopt_meta[s as usize].2 == 0
                {
                    self.jit.ic_deopt_meta.pop();
                }
            }
        }
        self.ic_inl_used = false;
        let mut g = ClearIcHint {
            jit: self,
            slot: deopt_slot,
        };
        g.jit.ic_inl_hint = Some(if native_ok {
            IcInlHint::Native {
                call_rip,
                primary: hint_primary,
                target,
            }
        } else {
            IcInlHint::Leaf {
                call_rip,
                target,
                deopt_slot,
            }
        });
        let res = g.jit.compile_inner(caller_rip);
        if !native_ok {
            if let (Some(s), Ok(host)) = (deopt_slot, res)
                && g.jit.ic_inl_used
            {
                g.jit.ic_deopt_meta[s as usize].2 = host;
                g.slot = None;
                g.jit.ic_deopt_slots_accounted += 1;
                super::IC_CALLINL_DEOPT_SLOTS_USED.fetch_add(1, Relaxed);
            } else if deopt_slot.is_none()
                && g.jit.cfg.ic_callinl_deopt > 0
                && res.is_ok()
                && g.jit.ic_inl_used
            {
                super::IC_CALLINL_NOSLOT.fetch_add(1, Relaxed);
            }
        }
        drop(g);
        self.need_verify = None;
    }

    /// Counter slot `s` of `data::IC_DEOPT` (`Config::ic_callinl_deopt`).
    fn ic_deopt_counter(&self, s: u32) -> &AtomicI32 {
        debug_assert!(s < super::data::IC_DEOPT_SLOTS);
        // SAFETY: inside `self.data` (`data::SIZE` covers `IC_DEOPT_SLOTS` 4-byte aligned i32s);
        // generated code reads and writes it with plain 32-bit loads and stores.
        unsafe {
            AtomicI32::from_ptr(
                self.data
                    .add((super::data::IC_DEOPT + 4 * s) as usize)
                    .cast(),
            )
        }
    }

    /// `Config::ic_callinl_deopt`: a guarded inlined `CallInd` site's
    /// miss countdown reached zero. Refuse that site for future inlining, drop the guarded-inlined
    /// caller block safely (undoing links, patching continuations, kicking looping callers,
    /// bumping the epoch), and recompile it with `ic_inl_hint = None` so it emits the plain IC.
    pub(super) fn ic_callinl_deopt(&mut self, slot: u32) {
        let Some(&(caller_rip, call_rip, host)) = self.ic_deopt_meta.get(slot as usize) else {
            return;
        };
        if host == 0 || self.ic_inl_refused.contains(&call_rip) {
            return;
        }
        let live = self.blocks.get(&caller_rip).is_some_and(|b| b.host == host);
        let parked = !live
            && self.dormant.get(&caller_rip).is_some_and(|k| {
                k.host == host || k.parked.as_ref().is_some_and(|b| b.host == host)
            });
        if !live && !parked {
            return;
        }
        self.ic_deopt_meta[slot as usize].2 = 0;
        self.ic_inl_refused.insert(call_rip);
        super::IC_CALLINL_DEOPTS.fetch_add(1, Relaxed);
        if live {
            self.drop_blocks(vec![caller_rip]);
            self.clear_memos();
            let _ = self.compile_inner(caller_rip);
            self.need_verify = None;
        } else {
            self.dormant.remove(&caller_rip);
            if self.keeps.get(&caller_rip).is_some_and(|k| k.host == host) {
                self.keeps.remove(&caller_rip);
            }
        }
    }

    /// The dispatcher reached `rip`, an exit or native code: an indirect-table entry for it
    /// whose host is no block and not the current `ec_call` is an ARM64EC entry the indirect
    /// stub of a replaced cache wrote after the replacement (its old `ec_call`). The current one
    /// goes there: an inline cache's miss compares the host with the current `ec_call` and asks
    /// for a fill otherwise, and the run loop skips the link of its last exit, so that site would
    /// dispatch on every call until the slot is overwritten.
    pub(super) fn ic_ec_refresh(&mut self, rip: u64) {
        if !(self.cfg.ic_calls || self.cfg.ic_jumps) || !self.is_native(rip) {
            return;
        }
        if let Some(h) = super::table_lookup(self.data, rip)
            && h != self.stubs.ec_call
            && !self.blocks.contains_key(&rip)
        {
            self.table_insert(rip, self.stubs.ec_call);
        }
    }
}

// The sentinels: EMPTY is the one value with bit 63 (the sites' TBNZ), OFF matches no user-space
// address and is not empty.
const _: () = assert!(EMPTY >> 63 == 1 && OFF >> 63 == 0 && OFF >= 1 << 48);

#[cfg(test)]
mod tests {
    use super::super::{Block, Config, Exit, Jit, Step, table_lookup};
    use crate::CpuState;

    fn ic_jit() -> Jit {
        Jit::new(Config {
            ic_calls: true,
            ic_jumps: true,
            ..Config::default()
        })
    }

    /// An ARM64EC entry left with a replaced cache's ec_call is given the current one when the
    /// dispatcher reaches its target; without inline caches it is left alone.
    #[test]
    fn stale_ec_entry_gets_the_current_ec_call() {
        const E: u64 = 0x7f12_3450_0000;
        const STALE: usize = 0x5555_0000;
        for ic in [true, false] {
            let mut j = if ic {
                ic_jit()
            } else {
                Jit::new(Config::default())
            };
            j.set_native_check(std::sync::Arc::new(|a| a == E));
            j.table_insert(E, STALE);
            let mut cpu = CpuState::new();
            cpu.rip = E;
            // SAFETY: native code: the lookup returns before reading guest memory.
            let s = unsafe { j.lookup(&mut cpu, &mut None) };
            assert!(matches!(s, Step::Exit(Exit::Boundary(E))));
            let want = if ic { j.stubs.ec_call } else { STALE };
            assert_eq!(table_lookup(j.data, E), Some(want));
        }
    }

    /// A dropped block's inline-cache sites leave the fill counts.
    #[test]
    fn dropped_block_forgets_its_ic_tries() {
        let mut j = ic_jit();
        let g = 0x40_0000u64;
        let host = j.cache.cursor();
        j.blocks.insert(
            g,
            Block {
                host,
                guest_lo: g,
                guest_end: g + 4,
                incoming: Vec::new(),
                host_len: 64,
                bounds: Vec::new(),
                states: Vec::new(),
                deps: Vec::new(),
                hash: 0,
                zone: None,
                bcond_slots: Box::new([]),
                conts: Box::new([]),
                ics: Box::new([(8, 32), (16, 40)]),
                ic_skips: Box::new([]),
                loops: false,
                pure_ret_leaf: false,
                ahead: Box::new([]),
                unit: false,
                region: false,
                canon: false,
                cached: false,
                inl_big: Box::new([]),
                dead_check_end: 0,
            },
        );
        j.ic_tries.insert((host + 8) as u64, 1);
        j.ic_tries.insert((host + 16) as u64, 2);
        j.ic_tries.insert(0x1234, 3);
        assert!(j.invalidate_blocks_inner(g, 4, vec![g]));
        assert_eq!(j.ic_tries.len(), 1);
        assert!(j.ic_tries.contains_key(&0x1234));
    }

    /// J3b (`Config::ic_miss_trim`): giving up an IC (`EMPTY -> OFF`, either on an exit target or
    /// after `TRIES` untranslated fills) patches its `b chk` skip word to `NOP`.
    #[test]
    fn j3b_ic_fill_off_trims_skip_to_nop() {
        use std::sync::atomic::{AtomicU32, AtomicU64, Ordering::Relaxed};

        for via_exit in [true, false] {
            let mut j = Jit::new(Config {
                ic_calls: true,
                ic_jumps: true,
                ic_miss_trim: true,
                link: true,
                ..Config::default()
            });
            let code = [
                super::super::a64::b_word(0, 12), // slot at +0
                super::super::a64::b_word(4, 12), // skip (`b chk`) at +4
                0xd61f_0140,                      // br x10 at +8
                super::super::a64::NOP,           // chk at +12
                super::EMPTY as u32,              // lit at +16 (8-byte aligned)
                (super::EMPTY >> 32) as u32,
            ];
            let host = j.cache.push(&code);
            let slot = host;
            let skip = host + 4;
            let lit = host + 16;
            let target = 0x50_0000u64;
            if via_exit {
                j.add_exit(target);
            }
            let epoch = j.epoch;
            let tries = if via_exit { 1 } else { super::TRIES };
            for k in 0..tries {
                j.ic_fill(slot, lit, Some(skip), target, epoch);
                // SAFETY: `skip` lives in our CodeCache and is 4-byte aligned.
                let sk_word = unsafe { AtomicU32::from_ptr(skip as *mut u32) }.load(Relaxed);
                // SAFETY: `lit` lives in our CodeCache and is 8-byte aligned.
                let cur_lit = unsafe { AtomicU64::from_ptr(lit as *mut u64) }.load(Relaxed);
                if k + 1 < tries {
                    assert_eq!(cur_lit, super::EMPTY);
                    assert_ne!(sk_word, super::super::a64::NOP);
                } else {
                    assert_eq!(cur_lit, super::OFF, "via_exit={via_exit}");
                    assert_eq!(sk_word, super::super::a64::NOP, "via_exit={via_exit}");
                    assert_eq!(j.stats.ic_off, 1, "via_exit={via_exit}");
                }
            }
        }
    }

    struct MmapBuf(*mut u8, usize);
    impl MmapBuf {
        fn new(bytes: &[u8]) -> Self {
            let len = bytes.len().max(4096).next_multiple_of(4096);
            // SAFETY: fresh private anonymous RW mapping.
            let p = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    len,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_PRIVATE | libc::MAP_ANON,
                    -1,
                    0,
                )
            };
            assert_ne!(p, libc::MAP_FAILED, "mmap failed");
            // SAFETY: `p` has `len >= bytes.len()` writable bytes.
            unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), p as *mut u8, bytes.len()) };
            Self(p as *mut u8, len)
        }
        fn addr(&self) -> u64 {
            self.0 as u64
        }
    }
    impl Drop for MmapBuf {
        fn drop(&mut self) {
            // SAFETY: unmapping our own mapping.
            unsafe { libc::munmap(self.0 as *mut libc::c_void, self.1) };
        }
    }

    static IC_COUNTERS: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// `IC_CALLINL_DEOPT_SLOTS_USED`, `IC_CALLINL_NOSLOT` and `IC_CALLINL_DEOPTS` are
    /// process-wide and tests assert exact deltas, so every test that makes a `callinl` `Jit`
    /// takes turns; `Jit::drop` changes them too, so take the guard first so it drops last.
    fn counters_turn() -> std::sync::MutexGuard<'static, ()> {
        IC_COUNTERS.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn callinl_jit(_turn: &std::sync::MutexGuard<'static, ()>) -> Jit {
        Jit::new(Config {
            ic_calls: true,
            ic_jumps: true,
            ic_callinl: true,
            ic_miss_trim: true,
            link: true,
            call_cont: true,
            unit_cap: 0,
            tier2: 0,
            ..Config::default()
        })
    }

    /// Finding 1: `maybe_ic_inline` must bail when `caller_rip` has `tier2::T1_HEAD` set (kept
    /// tier-1 head of a promoted tier-2 region), leaving the kept head block intact.
    #[test]
    fn j4_maybe_ic_inline_bails_on_t1_head() {
        let turn = counters_turn();
        // caller: `call *%rdx; add $1, %eax; ret`
        let caller_bytes: [u8; 6] = [0xff, 0xd2, 0x83, 0xc0, 0x01, 0xc3];
        // leaf: `mov $7, %eax; ret`
        let leaf_bytes: [u8; 6] = [0xb8, 0x07, 0x00, 0x00, 0x00, 0xc3];
        let mut image = vec![0x90u8; 0x8000];
        image[..caller_bytes.len()].copy_from_slice(&caller_bytes);
        image[0x4000..0x4000 + leaf_bytes.len()].copy_from_slice(&leaf_bytes);
        let mem = MmapBuf::new(&image);
        let head = mem.addr();
        let leaf = head + 0x4000;

        let mut j = callinl_jit(&turn);
        j.compile_inner(head).expect("compile head");
        j.compile_inner(leaf).expect("compile leaf");

        // Move the tier-1 head block under `T1_HEAD | head` exactly as `t2_install` does.
        let t1_key = super::super::tier2::T1_HEAD | head;
        let b = j.blocks.remove(&head).expect("head block");
        let orig_host = b.host;
        j.unindex(head, &b);
        j.index(t1_key, &b);
        j.blocks.insert(t1_key, b);

        let (slot, lit, skip) = {
            let b = &j.blocks[&t1_key];
            let (s_off, l_off) = b.ics[0];
            let sk = b
                .ic_skips
                .iter()
                .find(|x| x.0 == s_off)
                .map(|x| b.host + x.1 as usize);
            (b.host + s_off as usize, b.host + l_off as usize, sk)
        };
        let epoch = j.epoch;
        j.ic_fill(slot, lit, skip, leaf, epoch);

        assert!(
            j.blocks.contains_key(&t1_key),
            "kept tier-1 head block must not be dropped by maybe_ic_inline"
        );
        assert_eq!(j.blocks[&t1_key].host, orig_host);
        assert!(
            !j.ic_inl_tried.contains(&t1_key),
            "T1_HEAD key must not be recorded in ic_inl_tried"
        );
    }

    /// Finding 2: replacing a looping caller in `maybe_ic_inline` must keep normal `drop_blocks`
    /// kick semantics (`kick_all_running`), so a thread spinning in the old caller reaches a safe
    /// point and observes any subsequent SMC.
    #[test]
    fn j4_maybe_ic_inline_kicks_looping_caller() {
        let turn = counters_turn();
        super::super::fault::install_guest_faults();
        // looping caller: `1: call *%rdx; dec %ebx; jnz 1b; ret`
        //   ff d2       call rdx
        //   ff cb       dec ebx
        //   75 fa       jnz -6 (back to `call rdx`)
        //   c3          ret
        let caller_bytes: [u8; 7] = [0xff, 0xd2, 0xff, 0xcb, 0x75, 0xfa, 0xc3];
        // leaf: `mov $7, %eax; ret`
        let leaf_bytes: [u8; 6] = [0xb8, 0x07, 0x00, 0x00, 0x00, 0xc3];
        let mut image = vec![0x90u8; 0x8000];
        image[..caller_bytes.len()].copy_from_slice(&caller_bytes);
        image[0x4000..0x4000 + leaf_bytes.len()].copy_from_slice(&leaf_bytes);
        let mem = MmapBuf::new(&image);
        let caller = mem.addr();
        let leaf = caller + 0x4000;

        let mut j = callinl_jit(&turn);
        j.compile_inner(caller).expect("compile looping caller");
        j.compile_inner(leaf).expect("compile leaf");
        assert!(
            j.blocks[&caller].loops,
            "caller block must be a looping block"
        );

        let (slot, lit, skip) = {
            let b = &j.blocks[&caller];
            let (s_off, l_off) = b.ics[0];
            let sk = b
                .ic_skips
                .iter()
                .find(|x| x.0 == s_off)
                .map(|x| b.host + x.1 as usize);
            (b.host + s_off as usize, b.host + l_off as usize, sk)
        };

        struct CpuReg(Box<CpuState>);
        impl Drop for CpuReg {
            fn drop(&mut self) {
                super::super::fault::forget_cpu(&mut *self.0);
            }
        }
        let mut reg = CpuReg(Box::default());
        super::super::fault::note_running(std::ptr::null(), &mut *reg.0);
        assert_eq!(reg.0.pending_byte(0), 0);

        let epoch = j.epoch;
        j.ic_fill(slot, lit, skip, leaf, epoch);

        assert!(
            j.ic_inl_tried.contains(&caller),
            "looping non-region caller should have been inlined"
        );
        assert_eq!(
            reg.0.pending_byte(0),
            crate::state::PENDING_KICK,
            "dropping a looping caller in maybe_ic_inline must kick running threads"
        );
    }

    /// Finding 2: `maybe_ic_inline` must skip tier-1 multi-path regions (`b.region == true`) so
    /// a multi-path region is never downgraded to a single linear block covering less.
    #[test]
    fn j4_maybe_ic_inline_skips_tier1_region() {
        let turn = counters_turn();
        let caller_bytes: [u8; 6] = [0xff, 0xd2, 0x83, 0xc0, 0x01, 0xc3];
        let leaf_bytes: [u8; 6] = [0xb8, 0x07, 0x00, 0x00, 0x00, 0xc3];
        let mut image = vec![0x90u8; 0x8000];
        image[..caller_bytes.len()].copy_from_slice(&caller_bytes);
        image[0x4000..0x4000 + leaf_bytes.len()].copy_from_slice(&leaf_bytes);
        let mem = MmapBuf::new(&image);
        let caller = mem.addr();
        let leaf = caller + 0x4000;

        let mut j = callinl_jit(&turn);
        j.compile_inner(caller).expect("compile caller");
        j.compile_inner(leaf).expect("compile leaf");
        let orig_host = {
            let b = j.blocks.get_mut(&caller).expect("caller block");
            b.region = true;
            b.host
        };
        let (slot, lit, skip) = {
            let b = &j.blocks[&caller];
            let (s_off, l_off) = b.ics[0];
            let sk = b
                .ic_skips
                .iter()
                .find(|x| x.0 == s_off)
                .map(|x| b.host + x.1 as usize);
            (b.host + s_off as usize, b.host + l_off as usize, sk)
        };
        let epoch = j.epoch;
        j.ic_fill(slot, lit, skip, leaf, epoch);

        assert_eq!(
            j.blocks[&caller].host, orig_host,
            "tier-1 multi-path region caller must not be replaced by maybe_ic_inline"
        );
        assert!(
            !j.ic_inl_tried.contains(&caller),
            "tier-1 region caller must be skipped before recording in ic_inl_tried"
        );
    }

    /// A site marked in `ic_inl_refused` must not be re-inlined by
    /// `maybe_ic_inline` even when `ic_inl_tried` no longer contains `caller` (e.g., after cache
    /// unit eviction).
    #[test]
    fn j4_ic_inl_refused_blocks_maybe_ic_inline() {
        let turn = counters_turn();
        let caller_bytes: [u8; 6] = [0xff, 0xd2, 0x83, 0xc0, 0x01, 0xc3];
        let leaf_bytes: [u8; 6] = [0xb8, 0x07, 0x00, 0x00, 0x00, 0xc3];
        let mut image = vec![0x90u8; 0x8000];
        image[..caller_bytes.len()].copy_from_slice(&caller_bytes);
        image[0x4000..0x4000 + leaf_bytes.len()].copy_from_slice(&leaf_bytes);
        let mem = MmapBuf::new(&image);
        let caller = mem.addr();
        let leaf = caller + 0x4000;

        let mut j = callinl_jit(&turn);
        j.compile_inner(caller).expect("compile caller");
        j.compile_inner(leaf).expect("compile leaf");
        let orig_host = j.blocks[&caller].host;
        j.ic_inl_refused.insert(caller);

        let (slot, lit, skip) = {
            let b = &j.blocks[&caller];
            let (s_off, l_off) = b.ics[0];
            let sk = b
                .ic_skips
                .iter()
                .find(|x| x.0 == s_off)
                .map(|x| b.host + x.1 as usize);
            (b.host + s_off as usize, b.host + l_off as usize, sk)
        };
        let epoch = j.epoch;
        j.ic_fill(slot, lit, skip, leaf, epoch);

        assert_eq!(
            j.blocks[&caller].host, orig_host,
            "refused site must stay a plain IC block"
        );
        assert!(
            !j.ic_inl_tried.contains(&caller),
            "refused site must bail before inserting into ic_inl_tried"
        );
    }

    /// If a guarded-inlined caller was parked into `dormant` before
    /// `ic_callinl_deopt` acquires the lock, deopt must still refuse `call_rip`, discard the
    /// matching dormant entry, clear the slot's host, and count the deopt.
    #[test]
    fn j4_ic_callinl_deopt_discards_dormant_and_refuses() {
        use super::super::{IC_CALLINL_DEOPTS, Keep};
        use std::sync::atomic::Ordering::Relaxed;

        let turn = counters_turn();
        let caller_bytes: [u8; 6] = [0xff, 0xd2, 0x83, 0xc0, 0x01, 0xc3];
        let leaf_bytes: [u8; 6] = [0xb8, 0x07, 0x00, 0x00, 0x00, 0xc3];
        let mut image = vec![0x90u8; 0x8000];
        image[..caller_bytes.len()].copy_from_slice(&caller_bytes);
        image[0x4000..0x4000 + leaf_bytes.len()].copy_from_slice(&leaf_bytes);
        let mem = MmapBuf::new(&image);
        let caller = mem.addr();
        let leaf = caller + 0x4000;

        let mut j = callinl_jit(&turn);
        j.cfg.jitapp = true;
        j.cfg.ic_callinl_deopt = 4;
        j.compile_inner(caller).expect("compile caller");
        j.compile_inner(leaf).expect("compile leaf");

        let (slot, lit, skip) = {
            let b = &j.blocks[&caller];
            let (s_off, l_off) = b.ics[0];
            let sk = b
                .ic_skips
                .iter()
                .find(|x| x.0 == s_off)
                .map(|x| b.host + x.1 as usize);
            (b.host + s_off as usize, b.host + l_off as usize, sk)
        };
        let epoch = j.epoch;
        j.ic_fill(slot, lit, skip, leaf, epoch);

        assert_eq!(j.ic_deopt_meta.len(), 1, "expected 1 deopt slot");
        let (meta_caller, call_rip, host) = j.ic_deopt_meta[0];
        assert_eq!(meta_caller, caller);
        assert_ne!(host, 0);

        // Simulate `invalidate_written` parking the guarded-inlined block into `dormant`
        // between the `IC_DEOPT` exit and `ic_callinl_deopt` taking the lock.
        let parked_block = j.blocks.remove(&caller).expect("guarded-inlined caller");
        assert_eq!(parked_block.host, host);
        j.dormant.insert(
            caller,
            Box::new(Keep {
                host,
                runs: Box::new([]),
                bytes: Box::new([]),
                body: None,
                tags: None,
                parked: Some(parked_block),
            }),
        );

        let deopts0 = IC_CALLINL_DEOPTS.load(Relaxed);
        j.ic_callinl_deopt(0);

        assert!(
            j.ic_inl_refused.contains(&call_rip),
            "deopt of a parked caller must refuse call_rip"
        );
        assert!(
            !j.dormant.contains_key(&caller),
            "deopt of a parked caller must discard the matching dormant entry"
        );
        assert_eq!(
            j.ic_deopt_meta[0].2, 0,
            "deopt of a parked caller must clear the slot's host"
        );
        assert_eq!(
            IC_CALLINL_DEOPTS.load(Relaxed) - deopts0,
            1,
            "deopt of a parked caller must count the deopt"
        );
    }

    /// SMC invalidation must clear `ic_inl_refused` even when no
    /// live block covers the range (`dead.is_empty()`) and whenever a write overlaps any byte of
    /// `[call_rip, call_rip + 15)`.
    #[test]
    fn j4_ic_inl_refused_smc_cleanup_empty_dead_and_interior_writes() {
        let turn = counters_turn();
        let mut j = callinl_jit(&turn);
        let call_rip = 0x40_1000u64;

        // (a) No live block (`dead.is_empty()`): first-byte invalidation must still clear.
        j.ic_inl_refused.insert(call_rip);
        assert!(!j.invalidate(call_rip, 1));
        assert!(
            !j.ic_inl_refused.contains(&call_rip),
            "invalidate with dead.is_empty() must still clear ic_inl_refused"
        );

        // (b) Interior-byte writes inside `[call_rip, call_rip + 15)` must clear.
        j.ic_inl_refused.insert(call_rip);
        j.invalidate(call_rip + 2, 4);
        assert!(
            !j.ic_inl_refused.contains(&call_rip),
            "interior-byte write [call_rip+2, call_rip+6) must clear ic_inl_refused"
        );

        j.ic_inl_refused.insert(call_rip);
        j.invalidate(call_rip + 14, 1);
        assert!(
            !j.ic_inl_refused.contains(&call_rip),
            "last-byte write at call_rip+14 must clear ic_inl_refused"
        );

        // (c) Non-overlapping or zero-length writes must keep `call_rip` refused.
        j.ic_inl_refused.insert(call_rip);
        j.invalidate(call_rip + 15, 4);
        j.invalidate(call_rip - 4, 4);
        j.invalidate(call_rip + 2, 0);
        assert!(
            j.ic_inl_refused.contains(&call_rip),
            "disjoint and zero-length invalidations must preserve ic_inl_refused"
        );
    }

    /// When `maybe_ic_inline` triggers a recompile that publishes
    /// without inlining the site (e.g. `max_block_insts` leaves no room for the leaf), the
    /// speculative `ic_deopt_meta` slot must be returned rather than leaked.
    #[test]
    fn j4_ic_deopt_slot_not_leaked_when_recompile_does_not_inline() {
        let turn = counters_turn();
        // 4 insts: `nop; nop; call *%rdx; ret`
        let caller_bytes: [u8; 5] = [0x90, 0x90, 0xff, 0xd2, 0xc3];
        // 3 insts: `add $1, %eax; add $2, %eax; ret`
        let leaf_bytes: [u8; 7] = [0x83, 0xc0, 0x01, 0x83, 0xc0, 0x02, 0xc3];
        let mut image = vec![0x90u8; 0x8000];
        image[..caller_bytes.len()].copy_from_slice(&caller_bytes);
        image[0x4000..0x4000 + leaf_bytes.len()].copy_from_slice(&leaf_bytes);
        let mem = MmapBuf::new(&image);
        let caller = mem.addr();
        let leaf = caller + 0x4000;

        let mut j = callinl_jit(&turn);
        j.cfg.max_block_insts = 4;
        j.cfg.ic_callinl_deopt = 8;
        j.compile_inner(caller).expect("compile caller");
        j.compile_inner(leaf).expect("compile leaf");

        let (slot, lit, skip) = {
            let b = &j.blocks[&caller];
            let (s_off, l_off) = b.ics[0];
            let sk = b
                .ic_skips
                .iter()
                .find(|x| x.0 == s_off)
                .map(|x| b.host + x.1 as usize);
            (b.host + s_off as usize, b.host + l_off as usize, sk)
        };
        let epoch = j.epoch;
        j.ic_fill(slot, lit, skip, leaf, epoch);

        assert!(
            j.ic_deopt_meta.is_empty(),
            "declined recompile must pop its unused ic_deopt_meta slot (got len={})",
            j.ic_deopt_meta.len()
        );
        assert!(
            !j.blocks[&caller].ics.is_empty(),
            "declined recompile must remain a plain IC block"
        );
    }

    /// Track committed `data::IC_DEOPT` slots in `IC_CALLINL_DEOPT_SLOTS_USED`
    /// (reset on `flush`/`Drop`), count guarded inlines that received no slot once all
    /// `IC_DEOPT_SLOTS` (4096) are exhausted in `IC_CALLINL_NOSLOT`, and do not count when
    /// `ic_callinl_deopt == 0`.
    #[test]
    fn j4_ic_deopt_slot_cap_counts_noslot_and_tracks_used() {
        use super::super::{IC_CALLINL_DEOPT_SLOTS_USED, IC_CALLINL_NOSLOT, IC_DEOPT_SLOTS};
        use std::sync::atomic::Ordering::Relaxed;

        let turn = counters_turn();
        let caller_bytes: [u8; 6] = [0xff, 0xd2, 0x83, 0xc0, 0x01, 0xc3];
        let leaf_bytes: [u8; 6] = [0xb8, 0x07, 0x00, 0x00, 0x00, 0xc3];
        let mut image = vec![0x90u8; 0x8000];
        image[..caller_bytes.len()].copy_from_slice(&caller_bytes);
        image[0x4000..0x4000 + leaf_bytes.len()].copy_from_slice(&leaf_bytes);
        let mem = MmapBuf::new(&image);
        let caller = mem.addr();
        let leaf = caller + 0x4000;

        let trigger = |j: &mut Jit| {
            j.compile_inner(caller).expect("compile caller");
            j.compile_inner(leaf).expect("compile leaf");
            let (slot, lit, skip) = {
                let b = &j.blocks[&caller];
                let (s_off, l_off) = b.ics[0];
                let sk = b
                    .ic_skips
                    .iter()
                    .find(|x| x.0 == s_off)
                    .map(|x| b.host + x.1 as usize);
                (b.host + s_off as usize, b.host + l_off as usize, sk)
            };
            let epoch = j.epoch;
            j.ic_fill(slot, lit, skip, leaf, epoch);
        };

        // 1. Normal guarded inline allocates 1 slot, bumps used counter, and `flush()` releases it.
        {
            let mut j = callinl_jit(&turn);
            j.cfg.ic_callinl_deopt = 8;
            let used0 = IC_CALLINL_DEOPT_SLOTS_USED.load(Relaxed);
            let noslot0 = IC_CALLINL_NOSLOT.load(Relaxed);
            trigger(&mut j);
            assert_eq!(j.ic_deopt_meta.len(), 1);
            assert_eq!(
                IC_CALLINL_DEOPT_SLOTS_USED.load(Relaxed) - used0,
                1,
                "committed deopt slot must increment IC_CALLINL_DEOPT_SLOTS_USED"
            );
            assert_eq!(IC_CALLINL_NOSLOT.load(Relaxed) - noslot0, 0);
            j.flush();
            assert_eq!(j.ic_deopt_meta.len(), 0);
            assert_eq!(
                IC_CALLINL_DEOPT_SLOTS_USED.load(Relaxed),
                used0,
                "flush() must release this Jit's accounted deopt slots"
            );
        }

        // 2. Saturated table (4096 slots full): guarded inline still commits, no new slot, and
        // `IC_CALLINL_NOSLOT` increments by 1.
        {
            let mut j = callinl_jit(&turn);
            j.cfg.ic_callinl_deopt = 8;
            j.ic_deopt_meta
                .resize(IC_DEOPT_SLOTS as usize, (0x1000, 0x1000, 0));
            let used0 = IC_CALLINL_DEOPT_SLOTS_USED.load(Relaxed);
            let noslot0 = IC_CALLINL_NOSLOT.load(Relaxed);
            trigger(&mut j);
            assert!(
                j.blocks[&caller].ics.is_empty(),
                "saturated deopt table must still allow guarded inline"
            );
            assert_eq!(j.ic_deopt_meta.len(), IC_DEOPT_SLOTS as usize);
            assert_eq!(IC_CALLINL_DEOPT_SLOTS_USED.load(Relaxed), used0);
            assert_eq!(
                IC_CALLINL_NOSLOT.load(Relaxed) - noslot0,
                1,
                "guarded inline with saturated deopt table must increment IC_CALLINL_NOSLOT"
            );
            drop(j);
            assert_eq!(
                IC_CALLINL_DEOPT_SLOTS_USED.load(Relaxed),
                used0,
                "dropping Jit must not underflow IC_CALLINL_DEOPT_SLOTS_USED"
            );
        }

        // 3. `ic_callinl_deopt == 0` (off): guarded inline must not increment `IC_CALLINL_NOSLOT`.
        {
            let mut j = callinl_jit(&turn);
            j.cfg.ic_callinl_deopt = 0;
            let noslot0 = IC_CALLINL_NOSLOT.load(Relaxed);
            trigger(&mut j);
            assert!(j.blocks[&caller].ics.is_empty());
            assert_eq!(
                IC_CALLINL_NOSLOT.load(Relaxed) - noslot0,
                0,
                "ic_callinl_deopt=0 must not count as noslot"
            );
        }
    }
}

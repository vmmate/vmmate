//! Basic-block translator: x86-64 [`Inst`]s -> AArch64 code.
//!
//! Guest GPRs/XMMs live in pinned host registers, flags are lazy (x22..x25) and consumed by
//! native compares when the producer is known within the block. Anything not translated
//! natively runs through the interpreter helper (one instruction, full state spill/reload).

use super::a64::{self, Asm, Cond, Perm, R, V, ZR};
use super::profile::{cause, class};
use super::*;
use crate::decode::{FpOp, FpTy, Mem, NO_REG, Op, Operand, P4, Pi, Rep, Seg, Vx};
use crate::state::{fl, off, reg};

/// The scratch register a split-lock marker names (`Tr::split_tail`: ORR xN, XZR, xN right
/// after the fast path's B.NV), or None when `w` is no marker. N = 31 (ZR): no scratch.
pub(crate) fn split_marker(w: u32) -> Option<u32> {
    (w & 0xffe0_ffe0 == 0xaa00_03e0 && (w >> 16) & 31 == w & 31).then_some(w & 31)
}

/// Is `w` the B.NV of a split-lock fast path (`Tr::split_tail`)?
pub(crate) fn is_b_nv(w: u32) -> bool {
    w & 0xff00_001f == 0x5400_000f
}

mod avx;
mod carried;
pub(super) mod defer;
pub(crate) mod flags2;
mod mmx;
pub(super) mod unit;
mod x87;
mod x87f64;
mod x87run;
pub mod x87splits;

pub use avx::{MADDKEEP_HITS, VRA_INPLACE, VRA_LOW_EVICTS, VRA_SPILLS, YWB_KEPT, YWB_RETRIES};
pub(crate) use defer::rollback_for;
pub use mmx::{
    MMX_LOOP_HEADS, MMX_STEADY_HEADS, MMX_WARM_HEADS, MMXR_KEPT, MMXR_RETRIES, MMXV_HITS,
    MMXV_LOADS, MMXWB_DEFERRED, MMXWB_STORES,
};
pub use x87f64::{
    X87_F64_JOINS, X87_F64_ROLLBACKS, X87_F64_RUNS, X87_F64_SKIPS, X87_G1_INTS, X87_G1_RETRIES,
    X87_G1_RUNS, X87_NEON_FNSTSW, X87_NEON_JCC, X87_NEON_RETRIES, X87_NEON_SIDE_EXITS,
    X87_NEON_ZONE_ENTRIES, X87_NEON_ZONE_RUNS, X87_PC64_ENTRIES, X87_PC64_RUNS, X87_RANGE_ENTRIES,
    X87_SHORT_RUNS, X87_STATIC_FORWARD_DEOPTS, X87_STATIC_RETRIES, X87_STATIC_RUNS,
    X87_STATIC_SPILLS, X87_STATIC_STORES, X87_TBZ_REACH,
};
pub use x87run::{X87_SCREEN_RETRIES, X87_SCREEN_ROLLBACKS, X87_SCREEN_RUNS, X87_SCREEN_SKIPS};

/// The vector register of a deferred run's NaN accumulator (defer.rs; the fault handler reads
/// it from the signal context).
pub(crate) const NAN_ACC: usize = avx::ACC as usize;
/// The second accumulator of a run under `Config::nan_acc2`.
pub(crate) const NAN_ACC2: usize = avx::ACC2 as usize;

/// Does an indirect CALL or JMP through `d` get an inline cache (jit/ic.rs)? Not through an
/// indexed memory operand (`[base + index * scale]`: a jump or call table, whose site takes many
/// targets, where the cache's compare would only add a branch to the probe).
fn ic_site(d: &Operand) -> bool {
    !matches!(d, Operand::Mem(m) if m.index != NO_REG)
}

/// A HeapAlloc/HeapFree call site bound to vmmate-heap's leaves ([`Tr::x64_heap_kind`]):
/// which leaf, and whether the call goes through a module's import thunk to the export.
#[derive(Clone, Copy)]
struct X64HeapSite {
    alloc: bool,
    thunk: bool,
}

/// LDR X17, <literal> with a zero offset ([`Asm::fix_bcond`] sets it: the same imm19 field).
const LDR_LIT_X17: u32 = 0x5800_0000 | X17;

pub(crate) struct Out {
    pub code: Vec<u32>,
    /// Byte offset in `code` where [`Tr::finish`] starts (end of hot body, before cold stubs).
    #[cfg(feature = "test-hooks")]
    pub fin: u32,
    pub ninsts: usize,
    pub nhelpers: usize,
    /// Its end at an x64 CALL or RET keeps flags live under Config::x64_flags_calls that the
    /// Windows x64 ABI rule drops (Stats::flags_call_blocks).
    pub flags_calls: bool,
    pub guest_lo: u64,
    pub guest_end: u64,
    /// Instruction boundaries: (host byte offset in `code`, guest address), ascending, for
    /// mapping a faulting host pc back to the guest instruction.
    pub bounds: Vec<(u32, u64)>,
    /// `Config::statemap`: the state record of each bounds entry whose state at its
    /// instruction's start is not tier 1's (by bounds index, ascending; jit/statemap.rs).
    pub states: Vec<(u32, super::statemap::InsnState)>,
    /// True when `states` holds any record other than an entry-carrier one
    /// (`Tr::carried_entry`'s `cform_entry` range). False when `states` is empty or holds
    /// entry-carrier records alone (JITAPP may keep and revive such blocks).
    pub other_records: bool,
    /// Bound native entries this block calls directly (i386 direct calls): the block is
    /// dropped with them when their code changes or the binding goes.
    pub deps: Vec<u64>,
    /// A bound entry's translation: host offset of the x86 body after the native code (where
    /// a decline continues), published for direct call sites (`Jit::body_slot`).
    pub body: Option<u32>,
    /// Hash of the guest bytes the block was translated from (every decoded instruction's
    /// address and bytes, threaded jumps included, as copied for decoding): telling a code
    /// rewrite from a data write next to code (smc).
    pub hash: u64,
    /// The (address, length) runs [`Out::hash`] covers, in order: [`rehash`] recomputes it from
    /// memory after the block's pages are write-protected (a write between the decoder's read
    /// and the protection is otherwise never seen). Empty: not checked.
    pub hashed: Vec<(u64, u8)>,
    /// Branches out of the block (to stubs): (byte offset in `code`, BL rather than B,
    /// absolute target). The code is emitted for address 0; [`Out::place`] fills them in.
    pub relocs: Vec<(u32, bool, usize)>,
    /// Host addresses the block holds that are particular to this process (a fixed
    /// MOVZ + 3 MOVK at the word offset): what a block moved to another process must have
    /// re-encoded (x86-emulator.md 10.10).
    pub hrelocs: Vec<(u32, HostRel)>,
    /// Link slots: (byte offset of the slot word, guest target, a call (BL)): where
    /// `Jit::link` patches a direct branch to the target's translation.
    pub slots: Vec<(u32, u64, bool)>,
    /// Guest addresses derived from the block's own rip that the code holds (word offsets of
    /// fixed MOVZ + 2 MOVK sequences, [`Tr::guest_imm`]): what moves when the image is loaded
    /// at another base (x86-tso-cache.md). None: the block holds such an address some other
    /// way (32-bit code, an EIP-relative 0x67 operand): valid at its own base only.
    pub grelocs: Option<Vec<u32>>,
    /// Cause tags (`VMMATE_X86_WALLPROF_TAGS`): runs of (first word, cause, opcode class),
    /// [`super::a64::Asm::tags`]. Empty when not recorded.
    pub tags: Vec<(u32, u8, u8)>,
    /// `Config::x87_zone_links`: the byte offsets of the code past the first instruction's
    /// zone switch (entered from a block in an x87 zone) and of the stub that enters it after
    /// the safe-point check (back edges).
    pub zone_entry: Option<(u32, u32)>,
    /// `Config::x87_zone_links`: exits left inside an x87 zone: (byte offset of the express
    /// word (a NOP before the exit's own zone switch), of the exit's link slot, of a B.cond
    /// that branches to the express word).
    pub zone_x: Vec<(u32, u32, Option<u32>)>,
    /// `Config::bcond_exact`: `(slot_off, bcond_off)` byte offsets for
    /// conditional exits whose `B.cond` branches directly to the slot word.
    pub bcond_slots: Vec<(u32, u32)>,
    /// `Config::call_cont`: the call continuations inside the block, as (byte offset of the
    /// continuation's first word, a NOP; byte offset of its exit to the dispatcher). Dropping
    /// the block patches each NOP into a branch to its exit, so a return predicted into the
    /// dropped code on any thread dispatches to a fresh translation (x86-emulator.md 10.47).
    pub conts: Vec<(u32, u32)>,
    /// `Config::ic_calls`, `ic_jumps`: the block's inline caches, as (byte offset of the link
    /// slot, byte offset of the 8-byte literal) (jit/ic.rs, x86-emulator.md 10.48).
    pub ics: Vec<(u32, u32)>,
    /// `Config::ic_miss_trim`: `(slot_off, skip_off)` byte offsets of the
    /// single-word `b chk` on each IC miss path patched to `NOP` once the IC leaves `EMPTY`.
    pub ic_skips: Vec<(u32, u32)>,
    /// The block branches back to its own entry inside its code (a loop that is one block: no
    /// link a drop could undo): dropping it kicks the running threads (XS1).
    pub loops: bool,
    /// `Config::leaf_poll`: strictly straight-line block with zero outgoing
    /// branches/calls/loops whose sole terminator is `Op::Ret`.
    pub pure_ret_leaf: bool,
    /// Byte offset its back edge branches to (the entry, or a loop head under
    /// `Config::ycache_loop`): what `Config::align` places at a window start. None when it
    /// has no back edge inside its code, or it is not known (a persistent-cache block's
    /// direct branch to its entry gives 0).
    pub loop_head: Option<u32>,
    /// The block checks its guest bytes at entry (`Config::given_up_checks`).
    pub checked: bool,
    /// A tier-1 local region (`Config::region_max`, docs/designs/x86-region-tier1.md): never
    /// saved by the persistent cache (its record could not carry the paths).
    pub region: bool,
    /// A function unit (TIER3 stage 1, `VMMATE_X86_UNIT`, translate/unit.rs): published as
    /// one block with several guest ranges ([`super::unitrt`]): dropped whole, never saved,
    /// staged or parked.
    pub unit: bool,
    /// `Config::call_inline_big`: the big leaves it inlined, by address (Jit::inl_copies).
    pub inl_big: Vec<u64>,
    /// `Config::ic_callinl`: true when this translation actually emitted a guarded IC leaf inline.
    pub ic_inl_used: bool,
    /// Byte offset past `byte_check` when entry flags are dead under [`Config::may_tear`] (0
    /// otherwise).
    pub dead_check_end: u32,
}

/// An inline cache's site (jit/ic.rs): its code at the end of the block ([`Tr::finish`]).
struct IcSite {
    /// The LDR (literal) of the compare and the B.NE taken on a miss.
    ldr: usize,
    miss: usize,
    /// The link slot (a BL for a call, a B for a jump).
    slot: usize,
    /// A call: where its code goes on after the call (the word after the BL).
    join: Option<usize>,
}

/// `Config::ic_callinl`: a guarded monomorphic-IC indirect call's out-of-line miss
/// path ([`Tr::ic_inl_tails`]).
struct IcInlMiss {
    /// Target-mismatch `CBNZ` emitted at the `CallInd` site.
    miss: usize,
    /// Guest return address pushed onto the guest stack before the guard.
    next: u64,
    /// Host byte offset right after the inlined leaf's `RET` where hit and miss paths merge.
    join: usize,
    /// Optional per-site leaky-bucket debt slot in `data::IC_DEOPT` (`Config::ic_callinl_deopt`).
    deopt_slot: Option<u32>,
    /// Optional `(tbnz_pos, back_pos)` for the out-of-line hit-side decay stub (`None` when
    /// `deopt_slot` is `None`).
    hit_decay: Option<(usize, usize)>,
    /// Arithmetic flags are statically dead entering the `CallInd` site under
    /// `Config::may_tear`, with no carrier or valid record produced before it; tag the `IC_DEOPT`
    /// exit word with `EXIT_CODE_DEAD` (bit 15) so `clean_exit_flags` resets `FOP = MATERIALIZED`.
    flags_dead: bool,
}

/// What a host address in a block stands for ([`Out::hrelocs`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostRel {
    /// The interpreter-helper instruction of the guest instruction at this address.
    HInst(u64),
    /// The T1 function of the native binding at this guest address.
    NativeFn(u64),
    /// The aux word of the native binding at this guest address.
    NativeAux(u64),
    /// The body word of the bound entry at this guest address (`Jit::body_slot`).
    BodySlot(u64),
    /// The ARM64EC function the x64 system-call stub at this guest address stands for.
    SyscallEc(u64),
    /// The context word of the native binding at this guest address (an index the host
    /// assigns in binding order: not the same in every process).
    NativeCtx(u64),
    /// The tier-2 function counter of the head at this guest address (Config::tier2_func,
    /// tier2/func.rs): its NOP's offset; the slot is this process's (Jit::t2f_resolve).
    T2Count(u64),
}

/// A branch out of the block, recorded instead of encoded ([`Out::relocs`]).
fn reloc(a: &mut Asm, relocs: &mut Vec<(u32, bool, usize)>, bl: bool, to: usize) {
    relocs.push((a.pos() as u32, bl, to));
    a.e(0);
}

impl Out {
    /// Encode the branches out of the block for its final address `base`.
    pub fn place(&mut self, base: usize) {
        for &(p, bl, to) in &self.relocs {
            let from = base + p as usize;
            let d = to as i64 - from as i64;
            assert!(
                (-(1i64 << 27)..1i64 << 27).contains(&d),
                "branch out of reach: {from:#x} -> {to:#x}"
            );
            self.code[p as usize / 4] = if bl {
                a64::bl_word(from, to)
            } else {
                a64::b_word(from, to)
            };
        }
    }
}

/// FNV-1a over guest instructions (Out::hash), and the runs it covered (Out::hashed).
struct CodeHash(u64, Vec<(u64, u8)>);

/// [`Config::xlate_pool`]: the working vectors of [`translate_with`] and [`Tr`], kept in the
/// Jit between translations with their room: taken at the start, given back cleared when the
/// translation is done (`Tr::give_scratch`) or, for those an [`Out`] carries, after its
/// publish (`Scratch::give_out`). A translation that fails drops what it took.
#[derive(Default)]
pub(crate) struct Scratch {
    insts: Vec<(u64, Inst, bool)>,
    hashed: Vec<(u64, u8)>,
    seg_start: Vec<usize>,
    inl: Vec<Inl>,
    live_after: Vec<u64>,
    exit_live: Vec<u64>,
    elide: Vec<bool>,
    fp: Vec<u32>,
    exits: Vec<u32>,
    cls: Vec<Option<(Option<bool>, defer::Rw)>>,
    slots: Vec<(usize, u64, bool)>,
    conts: Vec<(usize, u64)>,
    faults: Vec<(usize, u64, FaultExit)>,
    ymarks: Vec<(usize, u16, [u8; 16])>,
    grelocs: Vec<u32>,
    hrelocs: Vec<(u32, HostRel)>,
    out_slots: Vec<(u32, u64, bool)>,
    out_grelocs: Vec<u32>,
}

impl Scratch {
    /// After a publish: the room of the vectors of its [`Out`] that no block keeps.
    pub(crate) fn give_out(
        &mut self,
        hashed: Vec<(u64, u8)>,
        hrelocs: Vec<(u32, HostRel)>,
        slots: Vec<(u32, u64, bool)>,
        grelocs: Option<Vec<u32>>,
    ) {
        unpool(true, &mut self.hashed, hashed);
        unpool(true, &mut self.hrelocs, hrelocs);
        unpool(true, &mut self.out_slots, slots);
        if let Some(g) = grelocs {
            unpool(true, &mut self.out_grelocs, g);
        }
    }
}

/// An empty vector with `pool`'s room under [`Config::xlate_pool`] (`on`), else a new one.
pub(crate) fn pooled<T>(on: bool, pool: &mut Vec<T>) -> Vec<T> {
    let mut v = if on { std::mem::take(pool) } else { Vec::new() };
    v.clear();
    v
}

/// `v`'s room back into `pool` under [`Config::xlate_pool`] (`on`).
pub(crate) fn unpool<T>(on: bool, pool: &mut Vec<T>, mut v: Vec<T>) {
    if on {
        v.clear();
        *pool = v;
    }
}

impl CodeHash {
    fn new() -> Self {
        Self::with(Vec::new())
    }
    fn with(runs: Vec<(u64, u8)>) -> Self {
        CodeHash(0xcbf2_9ce4_8422_2325, runs)
    }
    fn mix(&mut self, b: u64) {
        self.0 ^= b;
        self.0 = self.0.wrapping_mul(0x0100_0000_01b3);
    }
    /// (addresses relative to the first one hashed: the same code at another image base hashes
    /// the same, so a cached block moved there matches a fresh translation; x86-tso-cache.md)
    fn inst(&mut self, addr: u64, bytes: &[u8]) {
        let origin = self.1.first().map_or(addr, |r| r.0);
        self.mix(addr.wrapping_sub(origin));
        for &x in bytes {
            self.mix(x as u64);
        }
        self.1.push((addr, bytes.len() as u8));
    }
}

/// A native binding's 16-byte entry window at `a` into the block's hash and its rechecked runs.
/// The bytes are read again here, after `window_matches` read them: when they no longer match
/// `b` (a write landed in between), the hash takes them with one byte changed, so the recheck
/// after the protection fails and the block is translated again (where `window_matches` then
/// decides afresh). An unreadable window adds nothing (`window_matches` refused it already).
fn hash_window(hash: &mut CodeHash, a: u64, b: &super::native::NativeBind) {
    let mut w = [0u8; 16];
    if super::xcopy::copy(&mut w, a) {
        if u128::from_le_bytes(w) & b.keep != b.head {
            w[0] ^= 0xff;
        }
        hash.inst(a, &w);
    }
}

/// Why an x87 fast path would take the helper (diagnostics: translate/x87.rs `slow_reason`).
pub(crate) fn x87_slow_reason(c: &crate::CpuState, i: &Inst, code: u16) -> &'static str {
    x87::slow_reason(c, i, code)
}

/// [`Tr::ring_push_body`]'s words in `a` under `cfg`: push (guest return `T0`, host
/// continuation) on the ring, the continuation being the instruction after the BL that follows
/// in `after_bl` instructions (a function region's call-out pushes tier 1's entry too,
/// tier2/lower.rs).
pub(crate) fn ring_push_words(a: &mut Asm, cfg: &Config, after_bl: i64) {
    if cfg.dispatch2 && cfg.ring_fault && super::ring_fault_fits() {
        // adr T1, cont ; stp T0, T1, [RING, #-16]! ; <bl> (a push past the page below the
        // ring faults, and jit::ring_wrap_fault moves the cursor to the top)
        a.adr(T1, 4 * (3 + after_bl));
        a.stp_pre(T0, T1, RING, -16);
        return;
    }
    if cfg.dispatch2 {
        // adr T1, cont ; stp T0, T1, [RING, #-16]! ; orr RING, RING, #RING_SIZE ; <bl>
        // (a push from the ring's bottom wraps to its top, losing that entry; a run starts
        // at the empty top: jit::ring_layout)
        a.adr(T1, 4 * (4 + after_bl));
        a.stp_pre(T0, T1, RING, -16);
        let ok = a.orr_imm(true, RING, RING, super::data::RING_SIZE as u64);
        debug_assert!(ok);
        return;
    }
    // adr T1, cont ; sub x17, x29, #16 ; bfi x29, x17, #0, #16 ; stp T0, T1, [x29] ; <bl>
    a.adr(T1, 4 * (5 + after_bl));
    a.sub_imm(true, X17, RING, 16);
    a.bfi(true, RING, X17, 0, 16);
    a.stp(T0, T1, RING, 0);
}

/// [`Tr::ring_pop`]'s words in `a` under `cfg`: the ring's top entry into (T0, T1) (a function
/// region's frame exit pops tier 1's entry too, tier2/lower.rs).
pub(crate) fn ring_pop_words(a: &mut Asm, cfg: &Config) {
    if cfg.dispatch2 {
        a.ldp_post(T0, T1, RING, 16);
        return;
    }
    a.ldp(T0, T1, RING, 0);
    a.add_imm(true, X17, RING, 16);
    a.bfi(true, RING, X17, 0, 16);
}

/// The words of [`Tr::table_probe_body`] without its counter (TABLE_PROBE_WORDS of them): T1 =
/// the host code of guest target x16 on a hit; returns the position of the forward branch taken
/// on a miss (a CBNZ under NZCV-CARRIER, which leaves NZCV alone, else a B.NE). A function
/// region's indirect call-out probes as tier 1 does (tier2/lower.rs).
pub(crate) fn table_probe_words(a: &mut Asm, carrier: bool) -> usize {
    a.eor_lsr(true, X17, X16, X16, 12);
    let ok = a.and_imm(true, X17, X17, (1 << super::data::TABLE_BITS) - 1);
    debug_assert!(ok);
    a.add_lsl(true, X17, TBL, X17, 4);
    a.ldp(T0, T1, X17, super::data::TABLE as i32);
    if carrier {
        // (NZCV-CARRIER: transfer code leaves NZCV alone)
        a.eor(true, X17, T0, X16);
        return a.cbz_fwd(true, true, X17);
    }
    a.cmp(true, T0, X16);
    a.bcond_fwd(Cond::Ne)
}

/// [`table_probe_words`]' length.
pub(crate) const TABLE_PROBE_WORDS: i64 = 6;

/// [`Out::hash`] recomputed from guest memory as it is now over `hashed` (fault-safe reads);
/// None when a byte cannot be read.
pub(crate) fn rehash(hashed: &[(u64, u8)]) -> Option<u64> {
    let mut h = CodeHash::new();
    let mut buf = [0u8; 32];
    let origin = hashed.first().map_or(0, |r| r.0);
    for &(a, n) in hashed {
        let b = buf.get_mut(..n as usize)?;
        if !super::xcopy::copy(b, a) {
            return None;
        }
        h.mix(a.wrapping_sub(origin));
        for &x in b.iter() {
            h.mix(x as u64);
        }
    }
    Some(h.0)
}

/// [`Out::hash`] of `bytes`, the bytes of `hashed`'s runs in order (as [`rehash`] reads them
/// from memory); None when `bytes` is not exactly their length.
pub(crate) fn hash_of(hashed: &[(u64, u8)], bytes: &[u8]) -> Option<u64> {
    let mut h = CodeHash::new();
    let origin = hashed.first().map_or(0, |r| r.0);
    let mut at = 0usize;
    for &(a, n) in hashed {
        let b = bytes.get(at..at + n as usize)?;
        at += n as usize;
        h.mix(a.wrapping_sub(origin));
        for &x in b {
            h.mix(x as u64);
        }
    }
    (at == bytes.len()).then_some(h.0)
}

const T2: R = 11;
const AD: R = 12;
const X16: R = 16;
/// Host register of the guest RSP.
const RSP_: R = GP[4];
const X17: R = 17;
/// Vector scratch: result / memory operand.
const VT: V = 16;
const VB: V = 17;

fn cc_mask(cc: u8) -> u64 {
    match cc >> 1 {
        0 => fl::OF,
        1 => fl::CF,
        2 => fl::ZF,
        3 => fl::CF | fl::ZF,
        4 => fl::SF,
        5 => fl::PF,
        6 => fl::SF | fl::OF,
        _ => fl::SF | fl::OF | fl::ZF,
    }
}

/// May this instruction raise a guest exception (a page fault at a memory operand or the
/// stack, a divide error, a trap, anything the interpreter helper may report)? Under
/// Config::fault_flags such an instruction reads every flag: its exception's context shows
/// them. False only for the forms named here, which touch registers alone; an instruction
/// that is not named is taken as one that can fault, so a new opcode costs a flag record at
/// worst. FWAIT is named: the #MF it delivers is [`fp_fault`]'s, under Config::fp_exceptions.
pub(crate) fn may_fault(i: &Inst) -> bool {
    match i.op {
        // (their memory operand is an address, never an access)
        Op::Lea | Op::Nop | Op::Fwait => false,
        Op::Mov
        | Op::Movzx
        | Op::Movsx
        | Op::Movsxd
        | Op::Xchg
        | Op::Bswap
        | Op::Cmov
        | Op::Setcc
        | Op::Cbw
        | Op::Cwd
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
        | Op::Mul
        | Op::Imul1
        | Op::Imul
        | Op::Shl
        | Op::Shr
        | Op::Sar
        | Op::Rol
        | Op::Ror
        | Op::Rcl
        | Op::Rcr
        | Op::Shld
        | Op::Shrd
        | Op::Bt
        | Op::Bts
        | Op::Btr
        | Op::Btc
        | Op::Bsf
        | Op::Bsr
        | Op::Tzcnt
        | Op::Lzcnt
        | Op::Popcnt
        | Op::Clc
        | Op::Stc
        | Op::Cmc
        | Op::Cld
        | Op::Std
        | Op::Lahf
        | Op::Sahf
        | Op::Jcc
        | Op::Jmp
        | Op::Loop
        | Op::Loope
        | Op::Loopne
        | Op::Jrcxz
        | Op::MovX { .. }
        | Op::Movss
        | Op::Movsd
        | Op::MovdQ
        | Op::MovqX
        | Op::Movhlps
        | Op::Movlhps
        | Op::Pi(_)
        | Op::Pshufd
        | Op::Pshufhw
        | Op::Pshuflw
        | Op::PshiftImm(..)
        | Op::Pmovmskb
        | Op::Movmsk(_)
        | Op::Shufps
        | Op::Shufpd
        | Op::Unpcklps
        | Op::Unpckhps
        | Op::Unpcklpd
        | Op::Unpckhpd => i.ops.iter().any(|o| matches!(o, Operand::Mem(_))),
        // register-only SSE, AVX, x87 and BMI forms: they raise nothing but float exceptions,
        // which only Config::fp_exceptions delivers ([`flag_rw_faults`] reads every flag at
        // them there). Not MASKMOVQ/MASKMOVDQU (an implicit store), LDMXCSR, FXRSTOR and the
        // XSAVE family (memory operands). A valid form decoded with an operand it does not
        // allow (#UD at run time) is taken as one that cannot fault: an invalid encoding only
        // ever raises #UD, and the flags in that context are the gap this accepts (X86-ABI-3
        // F3 cost: these forms in a loop kept its counter's record live across the back edge).
        Op::Fp(..)
        | Op::MovLo
        | Op::MovHi
        | Op::Pinsrw
        | Op::Pextrw
        | Op::Cvtsi2f(_)
        | Op::Cvtf2si(..)
        | Op::Cvtss2sd
        | Op::Cvtsd2ss
        | Op::Cvtdq2ps
        | Op::Cvtps2dq(_)
        | Op::Cvtdq2pd
        | Op::Cvtpd2dq(_)
        | Op::Cvtps2pd
        | Op::Cvtpd2ps
        | Op::Comi(..)
        | Op::Cmpf(_)
        | Op::Vx(_)
        | Op::Emms
        | Op::Pshufw
        | Op::Cvtpi(_)
        | Op::P4(_)
        | Op::Ptest(_)
        | Op::Blend(_)
        | Op::Blendv(_)
        | Op::Round(_)
        | Op::Dp(_)
        | Op::Mpsadbw
        | Op::Phminposuw
        | Op::Insertps
        | Op::Extractps
        | Op::Pextr(_)
        | Op::Pinsr(_)
        | Op::Pcmpstr(_)
        | Op::Crc32
        | Op::Vzero(_)
        | Op::Vbcast(_)
        | Op::Vins128
        | Op::Vext128
        | Op::Vperm2
        | Op::Vpermil(_)
        | Op::Vperm(_)
        | Op::Fma(..)
        | Op::Cvtph2ps
        | Op::Cvtps2ph
        | Op::Andn
        | Op::Bextr
        | Op::Blsx(_)
        | Op::Bzhi
        | Op::Pdep
        | Op::Pext
        | Op::Mulx
        | Op::Rorx
        | Op::Shx(_)
        | Op::X87(_)
        | Op::Fnstsw
        | Op::Fnclex
        | Op::Fninit => i.ops.iter().any(|o| matches!(o, Operand::Mem(_))),
        _ => true,
    }
}

/// Under Config::fp_exceptions (`hw`: at 1, where fpx::Mode::Hw runs generated code under
/// FPCR's trap enables), may this instruction deliver a float exception, or leave generated
/// code for the interpreter, which can deliver one at a later instruction before the next flag
/// producer? x87 instructions (a slow path that sets an unmasked flag leaves through FP_MODE,
/// and a waiting one is where #MF is delivered), FWAIT, FLDCW and LDMXCSR (their FP_STEP
/// exits), FXRSTOR and XRSTOR (FP_MODE), and with `hw` every SSE instruction that can raise
/// (its trap re-runs it in the interpreter, fault.rs `try_fp_trap`). Under Config::fault_flags these
/// read every flag ([`flag_rw_faults`]), so the #XM or #MF context shows the flags as they are
/// there; without it, as at any other fault, the live flags are exact and a dead flag may show
/// an older producer's value (the program cannot read it before it is written again), which
/// keeps the switch's masked code free of flag records.
pub(crate) fn fp_fault(i: &Inst, hw: bool) -> bool {
    matches!(
        i.op,
        Op::X87(_) | Op::Fwait | Op::Fldcw | Op::Ldmxcsr | Op::Fxrstor | Op::Xrstor
    ) || (hw && crate::interp::sse_raises(i.op))
}

/// [`flag_rw`] as liveness takes it under `cfg`: under Config::fault_flags an instruction that
/// can fault reads every arithmetic flag: any [`may_fault`] one, and with Config::fp_exceptions
/// the float ones of [`fp_fault`].
pub(crate) fn flag_rw_faults(i: &Inst, cfg: &Config) -> (u64, u64) {
    let (r, w) = flag_rw(i);
    let fpx = cfg.fp_exceptions;
    let fpx_on = fpx != crate::fpx::Switch::Off;
    // (float fault sites only under fault_flags (D4: masked code then carries no flag records);
    // there every SSE form that raises is one with fp_exceptions at either value: at `interp`
    // the interpreter delivers it)
    if cfg.fault_flags
        && (may_fault(i)
            || (fpx_on
                && (crate::interp::sse_raises(i.op) || fp_fault(i, fpx == crate::fpx::Switch::On))))
    {
        (fl::ARITH, w)
    } else {
        (r, w)
    }
}

/// (flags read, flags definitely written) of an instruction, for liveness.
pub(crate) fn flag_rw(i: &Inst) -> (u64, u64) {
    use fl::{AF, ARITH, CF, OF, PF, SF, ZF};
    let cnt = |o: &Operand| match o {
        Operand::Imm(v) => Some((*v as u64) & if i.size == 8 { 63 } else { 31 }),
        _ => None,
    };
    match i.op {
        Op::Add
        | Op::Or
        | Op::And
        | Op::Sub
        | Op::Xor
        | Op::Cmp
        | Op::Test
        | Op::Neg
        | Op::Imul
        | Op::Mul
        | Op::Imul1
        | Op::Div
        | Op::Idiv
        | Op::Popcnt
        | Op::Tzcnt
        | Op::Lzcnt
        | Op::Bsf
        | Op::Bsr
        | Op::Comi(..)
        | Op::Cmpxchg
        | Op::Xadd
        | Op::Popf => (0, ARITH),
        Op::Adc | Op::Sbb => (CF, ARITH),
        // ADCX: CF in and out, ADOX: OF; RDRAND/RDSEED write every arithmetic flag
        Op::Adx(false) => (CF, CF),
        Op::Adx(true) => (OF, OF),
        Op::Rdrand(_) => (0, ARITH),
        Op::Inc | Op::Dec => (0, ARITH & !CF),
        Op::Shl | Op::Shr | Op::Sar => match cnt(&i.ops[1]) {
            Some(0) | None => (0, 0),
            Some(_) => (0, ARITH),
        },
        Op::Shld | Op::Shrd => match cnt(&i.ops[2]) {
            Some(0) | None => (0, 0),
            Some(_) => (0, ARITH),
        },
        Op::Rol | Op::Ror => match cnt(&i.ops[1]) {
            Some(0) | None => (0, 0),
            Some(_) => (0, CF | OF),
        },
        Op::Rcl | Op::Rcr => match cnt(&i.ops[1]) {
            Some(0) => (0, 0),
            Some(_) => (CF, CF | OF),
            None => (CF, 0),
        },
        // CF only: ZF is kept by definition; SF, OF, AF and PF are undefined, and every x86
        // CPU and the interpreter keep them (`cmp; bt; jl` reads the CMP's)
        Op::Bt | Op::Bts | Op::Btr | Op::Btc => (0, CF),
        Op::Jcc | Op::Setcc | Op::Cmov => (cc_mask(i.cc), 0),
        Op::Loope | Op::Loopne => (ZF, 0),
        Op::Clc | Op::Stc => (0, CF),
        Op::Cmc => (CF, CF),
        Op::Lahf => (SF | ZF | AF | PF | CF, 0),
        Op::Sahf => (0, SF | ZF | AF | PF | CF),
        Op::Pushf => (ARITH, 0),
        Op::Cmps | Op::Scas => {
            if i.rep == Rep::None {
                (0, ARITH)
            } else {
                (0, 0)
            }
        }
        Op::Int3 | Op::Int | Op::Ud2 | Op::Hlt | Op::Syscall | Op::Icebp => (ARITH, 0),
        // INTO tests OF, and its trap's context shows every flag; SALC reads CF
        Op::Into => (ARITH, 0),
        Op::Salc => (CF, 0),
        // ZF only; the interpreter helper keeps the other flags (reads them all)
        Op::Lar | Op::Lsl | Op::Verr(_) => (ARITH, ZF),
        // FCMOVcc (DA/DB C0..DF) reads CF/ZF/PF; FCOMI/FUCOMI(P) (DB/DF E8..F7) write them
        Op::X87(code) => match code {
            0x2c0..=0x2df | 0x3c0..=0x3df => (CF | ZF | PF, 0),
            0x3e8..=0x3f7 | 0x7e8..=0x7f7 => (0, ARITH),
            _ => (0, 0),
        },
        // the interpreter computes (and stores) every arithmetic flag of these
        Op::Daa | Op::Das | Op::Aaa | Op::Aas => (CF | AF, ARITH),
        Op::Aam | Op::Aad => (0, ARITH),
        Op::Cmpxchg8b16 => (0, ZF),
        Op::Popa | Op::Pusha => (0, 0),
        // SSE4/AVX tests and string compares, BMI (the interpreter computes every flag)
        Op::Ptest(_) | Op::Pcmpstr(_) | Op::Andn | Op::Bextr | Op::Blsx(_) | Op::Bzhi => (0, ARITH),
        _ => (0, 0),
    }
}

/// OPT-X64 CARRIER_EDGE_TRIM: true when a `ycache_loop` / `mmx_warm` self-loop body
/// has no flag read, partial flag write, variable shift/rotate, or control transfer before its
/// first unelided full-`ARITH` flag writer. In that case, no instruction before the writer can
/// observe `self.known == Some((NZCV, 8))` or `self.nzcv == Some(NZCV)`, so the back edge may
/// branch to `yc_head` / `warm_head` with any valid lazy record in `FOP/FRES/FS1/FS2`.
fn head_allows_lazy_back(insts: &[(u64, Inst, bool)], elide: &[bool]) -> bool {
    for (k, (_, i, threaded)) in insts.iter().enumerate() {
        if *threaded {
            continue;
        }
        if matches!(
            i.op,
            Op::Add | Op::Sub | Op::Cmp | Op::Test | Op::And | Op::Or | Op::Xor | Op::Neg
        ) {
            if !elide[k] {
                return true;
            }
            continue;
        }
        if flag_rw(i) != (0, 0)
            || matches!(
                i.op,
                Op::Shl
                    | Op::Shr
                    | Op::Sar
                    | Op::Shld
                    | Op::Shrd
                    | Op::Rol
                    | Op::Ror
                    | Op::Rcl
                    | Op::Rcr
                    | Op::Cmps
                    | Op::Scas
                    | Op::Jcc
                    | Op::Jmp
                    | Op::JmpInd
                    | Op::Call
                    | Op::CallInd
                    | Op::Ret
                    | Op::Loop
                    | Op::Loope
                    | Op::Loopne
                    | Op::Jrcxz
            )
        {
            return false;
        }
    }
    false
}

/// Does x87/FPU instruction `i` leave the lazy-flags record (`FOP/FRES/FS1/FS2`, `RFLAGS`)
/// intact on both its native fast path and interpreter helper? (All x87/FPU ops except
/// FCOMI/FUCOMI(P), which write EFLAGS.)
pub(super) fn x87_keeps_known(i: &Inst) -> bool {
    matches!(
        i.op,
        Op::X87(_) | Op::Fnstsw | Op::Fldcw | Op::Fnstcw | Op::Fnclex | Op::Fninit | Op::Fwait
    ) && flag_rw(i).1 == 0
}

/// Inline CRT string paths handle inputs shorter than this many bytes when the export has a
/// T1 (the native heap/CRT lane's: ~10x faster than the byte loops on 4 KB strings); without
/// one they run to the end (faster than the emulated x86 body).
const CRT_INLINE_MAX: u32 = 64;
/// Bytes per round of the inline CRT string loops (a multiple divides CRT_INLINE_MAX).
const CRT_UNROLL: u32 = 8;
/// Code units handled inline by wide-string T0 paths (`wcslen`, `wcscmp`, `_wcsnicmp`);
/// 32 UTF-16 code units = 64 bytes (`CRT_INLINE_MAX`).
const WCS_INLINE_MAX: u32 = 32;
/// Code units per unrolled round of `wcslen`/`wcscmp` (divides `WCS_INLINE_MAX`).
const WCS_UNROLL: u32 = 8;

fn gp(n: u8) -> R {
    GP[n as usize]
}

fn mask(size: u8) -> u64 {
    crate::flags::size_mask(size as u64)
}

/// AArch64 condition equivalent to x86 condition base `b` (cc >> 1) after `cmp a, b` (or after
/// `cmp res, #0` for logical results); None for parity.
fn sub_map(b: u8) -> Option<Cond> {
    Some(match b {
        0 => Cond::Vs,
        1 => Cond::Lo,
        2 => Cond::Eq,
        3 => Cond::Ls,
        4 => Cond::Mi,
        5 => return None,
        6 => Cond::Lt,
        _ => Cond::Le,
    })
}

/// AArch64 condition for x86 condition base `b` when host NZCV holds the result of the
/// flag-setting AArch64 op that computed a producer of `kind` (SUBS for SUB/DEC, ADDS for
/// ADD/INC, ANDS/TST for LOGIC: C=0, V=0).
fn nz_map(kind: u64, b: u8) -> Option<Cond> {
    let uses_cf = matches!(b, 1 | 3);
    match kind {
        // CF = LT|UN, CF|ZF = !GT, PF = UN of an FCMP (ZF alone, EQ|UN, has no condition)
        NZ_FCMP => match b {
            1 => Some(Cond::Lt),
            3 => Some(Cond::Le),
            5 => Some(Cond::Vs),
            _ => None,
        },
        // OF of an elided IMUL (Config::v8_codegen): Cond::Ne iff signed product overflowed
        NZ_MUL_OV => (b == 0).then_some(Cond::Ne),
        _ if b == 5 => None,
        SUB | NZCV => sub_map(b),
        DEC if !uses_cf => sub_map(b),
        ADD if b == 1 => Some(Cond::Hs),
        ADD | INC if !uses_cf => sub_map(b),
        LOGIC if b == 1 => Some(Cond::Hs),
        LOGIC if b == 3 => Some(Cond::Eq),
        LOGIC => sub_map(b),
        _ => None,
    }
}

/// `Tr::nzcv` / `Tr::nz_cur` of an FCOMI/FUCOMI(P) (`Config::x87_neon_fcomi`): host NZCV is an
/// FCMP of ST(0) with ST(i) (or the same answer), and the lazy flags are MATERIALIZED. Not a
/// lazy-flags kind (those are below 0x100).
pub(super) const NZ_FCMP: u64 = 0x100;

/// `Tr::nzcv` / `Tr::nz_cur` of an elided `Op::Imul` (`Config::v8_codegen`): host NZCV's
/// `Cond::Ne` (`Z == 0`) holds iff the signed product overflowed (`OF == 1`).
pub(super) const NZ_MUL_OV: u64 = 0x101;

/// Lazy-flags kind an instruction produces through a flag-setting host op (sizes 4 and 8;
/// logic, ADD, SUB and CMP at sizes 1 and 2 too: their operands or result shifted to the
/// top, then TST / ADDS / SUBS).
/// A producer [`Tr::exit_record`] can write after the fact: INC or DEC of a 32/64-bit register
/// (its operand is its result less or more one), SUB of an immediate from one other than RSP
/// (its operand is its result plus the immediate: a counted loop's `sub $1,%edi; jnz`), CMP or
/// TEST of one with a register or an immediate (the operands unchanged at the Jcc after it).
fn exit_record_form(i: &Inst) -> bool {
    let [d, src, _] = i.ops;
    let reg = |o: &Operand| matches!(o, Operand::Gpr { .. });
    i.size >= 4
        && !i.lock
        && reg(&d)
        && match i.op {
            Op::Inc | Op::Dec => true,
            Op::Sub => {
                matches!(src, Operand::Imm(_))
                    && !matches!(d, Operand::Gpr { num, .. } if num == reg::RSP as u8)
            }
            Op::Cmp | Op::Test => reg(&src) || matches!(src, Operand::Imm(_)),
            _ => false,
        }
}

/// [`Tr::exit_rec`]: (the producer, `Tr::known` before it, the flags live after it).
type ExitRec = (Inst, Option<(u64, u8)>, u64);

/// A DIV/IDIV's rare paths (`Config::int_fast`, [`Tr::div_fast`]), emitted at the block's end
/// so that the common case falls through into the next instruction: the 64-bit (r/m32) or
/// 128-bit (DIV r/m64) dividend entered by `wide` (its branch, and where it rejoins: the
/// result moves), then the helper call entered by `slow` (#DE and the overflowing dividends),
/// and a branch back to `done`.
struct DivTail {
    addr: u64,
    inst: Inst,
    slow: Vec<usize>,
    wide: Option<(usize, usize)>,
    done: usize,
    start: usize,
}

fn nz_kind(i: &Inst) -> Option<u64> {
    let narrow = matches!(i.size, 1 | 2)
        && matches!(
            i.op,
            Op::And | Op::Test | Op::Or | Op::Xor | Op::Add | Op::Sub | Op::Cmp
        );
    if !(matches!(i.size, 4 | 8) || narrow) || (i.lock && matches!(i.ops[0], Operand::Mem(_))) {
        return None;
    }
    Some(match i.op {
        Op::Add => ADD,
        Op::Sub | Op::Cmp | Op::Neg => SUB,
        Op::And | Op::Test | Op::Or | Op::Xor => LOGIC,
        Op::Inc => INC,
        Op::Dec => DEC,
        _ => return None,
    })
}

/// [`nz_kind`], and under NZCV-CARRIER a 32/64-bit ADC / SBB, whose ADCS / SBCS leave nz_map's
/// ADD / SUB form (`Tr::adc_sbb_nzcv`): what the elision of a producer's record takes.
fn nzcv_kind(i: &Inst, cfg: &Config) -> Option<u64> {
    if cfg.v8_codegen
        && !cfg.carrier_on()
        && i.op == Op::Imul
        && matches!(i.size, 4 | 8)
        && !i.lock
        && helper_ops().is_empty()
    {
        return Some(NZ_MUL_OV);
    }
    if !(cfg.carrier_on() && matches!(i.op, Op::Adc | Op::Sbb) && matches!(i.size, 4 | 8)) {
        return nz_kind(i);
    }
    (!(i.lock && matches!(i.ops[0], Operand::Mem(_))) && helper_ops().is_empty())
        .then_some(if i.op == Op::Adc { ADD } else { SUB })
}

/// Elements between two stop checks in REPBULK's element loop (REP MOVS nearer than 64 bytes,
/// `Tr::string_element`; a power of two): the loop moves two elements per iteration and its
/// second RCX test is a TST against it, so the loop keeps its words and its taken branches per
/// element (a TST per element cost about 4 % there), and the check's three words come once per
/// 1024 elements, while 1024 elements take a few microseconds at most.
const REP_POLL_ELEMS: u64 = 1024;

enum FaultExit {
    /// Fault code is in x19 (after a helper).
    Dynamic,
    Fixed(u64),
    /// No fault: a request pending (`CpuState::pending` byte 0) stopped an interruptible
    /// instruction at a point where its registers are x86's (a REP string between elements, RIP
    /// at it): a dispatch exit, the run loop serves the request and the instruction restarts.
    /// `true`: a full barrier first (the REP's closing fence where generated code emulates TSO).
    Request(bool),
}

/// Where the taken edge of a conditional branch inside a tier-1 local region goes
/// (`Config::region_max`, docs/designs/x86-region-tier1.md).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Taken {
    /// A link slot, as a block's exit.
    Exit,
    /// The region's path (segment) with this number, translated out of line from the state
    /// after the branch.
    Path(usize),
    /// A unit's canonical head (segment) with this number (`Config::unit_cap`, translate/unit.rs).
    Join(usize),
}

/// What a region tells the translation of one instruction ([`Tr::rg`]).
#[derive(Clone, Copy)]
struct RgInst {
    /// The instruction ends its path (segment): what `last_addr` tells outside regions.
    last: bool,
    /// A conditional branch the path goes on after: its taken edge.
    fork: Option<Taken>,
    /// A unit segment's last instruction goes on inside the unit (`Config::unit_cap`): a JMP to
    /// one of its blocks, or a call whose return lands in one (the segment's end branches).
    goes_on: bool,
}

/// An inline RET guard's B.NE position, the FLAGS2 record pending at the RET, and the lazy
/// record's `known` kind its cold miss tail converts to the carrier ([`Tr::inl_miss`]).
type InlMiss = (usize, Option<flags2::Pend>, Option<Option<(u64, u8)>>);

/// `Config::v8_codegen` (S3.3): an elided `TEST`/`CMP` fused into the immediately following
/// `Op::Jcc` as a single `TBZ`/`TBNZ` or `CBZ`/`CBNZ` (or materialised back to `TST`/`CMP` +
/// `B.cond` if a backward loop target exceeds reach).
#[derive(Clone, Copy)]
enum FusedBr {
    Bit { r: R, bit: u32, nz: bool },
    Zero { r: R, sf: bool, nz: bool },
}

impl FusedBr {
    fn emit_fwd(self, a: &mut Asm, invert: bool) -> usize {
        match self {
            Self::Bit { r, bit, nz } => a.tbz_fwd(nz ^ invert, r, bit),
            Self::Zero { r, sf, nz } => a.cbz_fwd(sf, nz ^ invert, r),
        }
    }
    fn reaches(self, from: usize, to: usize) -> bool {
        match self {
            Self::Bit { .. } => a64::tbz_reaches(from, to),
            Self::Zero { .. } => a64::cbz_reaches(from, to),
        }
    }
    fn emit_to(self, a: &mut Asm, invert: bool, from: usize, to: usize) {
        match self {
            Self::Bit { r, bit, nz } => a.tbz(nz ^ invert, r, bit, from, to),
            Self::Zero { r, sf, nz } => a.cbz(sf, nz ^ invert, r, from, to),
        }
    }
    fn materialize(self, a: &mut Asm) -> Cond {
        match self {
            Self::Bit { r, bit, nz } => {
                let ok = a.tst_imm(bit >= 32, r, 1u64 << bit);
                debug_assert!(ok);
                if nz { Cond::Ne } else { Cond::Eq }
            }
            Self::Zero { r, sf, nz } => {
                a.cmp_imm(sf, r, 0);
                if nz { Cond::Ne } else { Cond::Eq }
            }
        }
    }
}

pub(super) struct Tr<'a> {
    jit: &'a mut Jit,
    a: Asm,
    /// Branches out of the block (Out::relocs).
    relocs: Vec<(u32, bool, usize)>,
    /// Host addresses particular to this process (Out::hrelocs).
    hrelocs: Vec<(u32, HostRel)>,
    /// Rip-derived guest addresses (Out::grelocs, as byte offsets here).
    grelocs: Vec<u32>,
    /// The block holds a rip-derived guest address that `guest_imm` could not tag.
    nopic: bool,
    /// The instruction being translated has a RIP-relative memory operand (`Inst::riprel`).
    riprel: bool,
    /// Guest address of the block entry (host offset 0).
    start: u64,
    cfg: Config,
    stubs: Stubs,
    /// Lazy-flags producer whose operands are in FOP (x13), FRES (x14), FS1 (x6), FS2 (x7):
    /// (kind, size).
    known: Option<(u64, u8)>,
    /// Host NZCV holds the previous instruction's flags (kind): set by the producer, valid for
    /// the next instruction only.
    nzcv: Option<u64>,
    nz_cur: Option<u64>,
    /// The current producer's lazy-flag store is unnecessary (its only consumer uses NZCV).
    elide: bool,
    /// `Config::v8_codegen`: x86 condition of a single immediately following `Op::Jcc` eligible
    /// for `TBZ`/`TBNZ`/`CBZ`/`CBNZ` fusion (`FusedBr`), and the fused branch passed to it.
    fuse_jcc_cc: Option<u8>,
    fused_br: Option<FusedBr>,
    /// `Config::lazy_fault_flags`: immediately following instruction is `Jcc`/`Setcc`/`Cmov`
    /// reading only `OF` (`(cc >> 1) == 0`) that will not force `f2_canon()` first, so `Op::Imul`
    /// keeps its 3/4-word NZCV check while leaving `mul_flags` pending in `PEND_IMUL`.
    imul_next_of: bool,
    /// Guest-GPR destination mask (`1 << reg`) of that `Setcc`/`Cmov` (0 for `Jcc`/mem), so
    /// `Op::Imul` stands down when `Setcc`/`Cmov` clobbers `p.guests` (`f2_keeps` would `f2_canon()`).
    imul_next_dst: u16,
    /// `Config::flags2`: the producer whose lazy-flag record is not written yet (its operands
    /// in guest registers, translate/flags2.rs); `known` is None meanwhile.
    f2: Option<flags2::Pend>,
    /// `Config::flags2`: fault exits (indexes into `faults`) of instructions that ran with a
    /// record pending, and that record: their stubs write it first.
    f2_faults: Vec<(usize, flags2::Pend)>,
    /// Config::flags2: the word after the pending producer's flag-setting form (host NZCV
    /// holds its flags there; [`Tr::f2_cond`] checks the words since).
    f2_nz: Option<usize>,
    /// `Config::rmw_pend`: `FOP` (`x13`) currently holds a guest value placed there by an
    /// `rmw_pend` producer (`Pend::names(FOP)`) and has not yet been overwritten by any valid
    /// lazy-flag op write on this path. Precise (unlike `known.is_none()`, which is also `None`
    /// while `FOP` holds a valid unknown-kind record such as after `shift_cl` or `ncall`).
    /// Checked by [`Tr::fop_clear_if_dirty`] at dead exits, `state_canon`, and elided sites.
    fop_stale: bool,
    /// Cached edge liveness (`live_in(edge, 2) != 0`) for the block-ending `Op::Jcc`, seeded from
    /// backward liveness so `jcc_sink_jcc` and `Op::Jcc` never re-query `Jit::live_in`.
    jcc_end_fall: Option<bool>,
    jcc_end_taken: Option<bool>,
    /// Config::fault_flags: the producer before the block-ending Jcc whose flag record goes on
    /// the Jcc's fall-through exit alone ([`Tr::exit_record`]): (it, `known` before it, the
    /// flags live there).
    exit_rec: Option<ExitRec>,
    /// Link slots: (position, guest target, is a call (BL)).
    slots: Vec<(usize, u64, bool)>,
    /// ... as given to `Out::slots` (finish).
    out_slots: Vec<(u32, u64, bool)>,
    out_conts: Vec<(u32, u32)>,
    faults: Vec<(usize, u64, FaultExit)>,
    /// Out-of-line x86 NaN fixups: (B.VS position, resume position, double?, a, b).
    nan_slow: Vec<(usize, usize, bool, Option<V>, V)>,
    /// Pending x87 slow paths and cold cases (translate/x87.rs `Tail`), emitted at the end.
    x87_tail: Vec<x87::Tail>,
    /// Inside a run of x87 instructions, under the default FPCR ([`Tr::x87_zone`]).
    x87z: bool,
    /// Emitted x87 tails and integer division tails ([`DivTail`]): (their instruction's code
    /// start, tail start, tail end), so a mutation of an instruction covers its out-of-line
    /// code too.
    x87_spans: Vec<(usize, usize, usize)>,
    /// Pending out-of-line paths of DIV/IDIV ([`Tr::div_fast`]), emitted by [`Tr::finish`].
    div_tail: Vec<DivTail>,
    /// `Config::x87_carry`: where the last x87 fast path ended (its epilogue stored CS and
    /// TAGS, which its registers still hold there; TOP too unless `x87_top_stale`), and the
    /// ends whose next instruction started right there and skipped its prologue (their slow
    /// tails reload the three).
    x87_done: usize,
    x87_carried: Vec<usize>,
    /// The instruction pushed: memory has the new TOP, the TOP register may not (P had it;
    /// FLD ST(i) uses TOP as scratch after its push).
    x87_top_stale: bool,
    /// `Config::x87_pe_sticky`: the next instruction of the block writes C1 before reading it
    /// ([`x87::writes_c1`]).
    x87_c1_dead: bool,
    /// `Config::x87_vcache`: run slots whose double v(24 + slot) holds (bit per slot), the
    /// current instruction's entry TOP relative to the run's first (slot of ST(i) = off + i),
    /// and whether the current instruction keeps the copies.
    x87_vc: u8,
    x87_off: u8,
    x87_vc_on: bool,
    /// ... of 256-bit packed arithmetic (both lanes, translate/avx.rs).
    nan_slow2: Vec<avx::NanSlow2>,
    /// Inline indirect-call table misses: (B.NE position, host continuation) -> the shared
    /// indirect stub with x30 = the continuation.
    ind_miss: Vec<(usize, usize)>,
    /// `Config::call_inline`: the instruction being translated, and the B.NE of each inlined
    /// RET's guard -> the shared indirect stub (x16 = the popped address).
    inl: Inl,
    /// (and the FLAGS2 record pending at the RET, I386-FSCOPE; and the lazy-record `known`
    /// kind to convert to the carrier on the cold miss tail, OPT-X64 CARRIER_EDGE_TRIM)
    inl_miss: Vec<InlMiss>,
    /// `Config::ic_callinl`: target-mismatch miss paths for guarded inlined
    /// `CallInd` sites.
    ic_inl_miss: Vec<IcInlMiss>,
    /// Block-entry suspend check branch (CBNZ) to the exit for this block's guest address.
    safe_point: Option<(usize, u64)>,
    /// Config::tier2_func: the counter's TBNZ, to its ask stub (tier2/func.rs).
    t2f_ask: Option<usize>,
    nhelpers: usize,
    /// Instruction boundaries (see [`Out::bounds`]).
    bounds: Vec<(u32, u64)>,
    /// See [`Out::deps`].
    deps: Vec<u64>,
    /// Watched `[-8, +16)` x64-heap entry/thunk windows folded into `CodeHash` at block end so
    /// `Jit::publish`'s post-protect rehash and `Keep::matches` reject any concurrent patch.
    x64_heap_hashed: Vec<(u64, [u8; super::native::X64_HEAP_WIN])>,
    /// A native entry emitted at a call site (direct call): its returns branch here (B
    /// placeholders to the call's continuation) instead of returning to the guest caller.
    site_done: Option<Vec<usize>>,
    /// Calls translated as direct native calls (decided while decoding).
    direct: Vec<(u64, DirectSite)>,
    /// The native entry being emitted has a T1 function (the inline CRT loops are bounded).
    crt_t1: bool,
    /// The address of the last memory operand [`Tr::ld`] computed into a register (plain
    /// ordering): a read-modify-write of the same operand stores through it
    /// ([`Tr::write_rmw`]) instead of computing it again. Reset at every instruction.
    mem_hint: Option<(Mem, R, i32)>,
    /// With [`Config::addr32_carry`]: the i386 address a plain MOV load or store left in AD, as
    /// (operand, displacement AD stands for, code position after the access), for the next
    /// instruction ([`Tr::access_addr`] takes it while nothing was emitted since; see there).
    ad_next: Option<(Mem, i32, usize)>,
    /// [`Tr::ad_next`] as the previous instruction left it, while this one is no join.
    ad_carry: Option<(Mem, i32, usize)>,
    /// The access being emitted is a plain MOV's (the Mov arm: no branch lands after it).
    ad_src: bool,
    /// Guest address of the block's last instruction.
    last_addr: u64,
    /// Within an MMX run (translate/mmx.rs): the x87 unit is in MMX state here.
    mmx_run: bool,
    /// The instruction before the current one was LFENCE/MFENCE/SFENCE, or (without
    /// Config::rdtsc_plain) there is none in this block. An RDTSC here reads the counter
    /// ordered (x86-faults lane, faithful.c tsc.cross_thread); under Config::fence_lite it
    /// also emits the DMB ISH a fence before it may have dropped, however many instructions
    /// and blocks earlier. With rdtsc_plain a block's first instruction,
    /// a LOOPSTEADY copy's head and a unit edge are not after one: a fence before a branch or at
    /// a block's end waits for every earlier access and the pipeline (DSB ISH; ISB), and one that
    /// left its barriers out owes them through fence_owed, so the RDTSC there may read plain
    /// (tests/rdtsc_steady.rs: the steady head's ordered read cost TGAP's i386 loop 3.9x).
    prev_fence: bool,
    /// The instruction before this one was LFENCE/MFENCE/SFENCE (in this block's straight
    /// line, not a path or unit edge): an RDTSC here emits the fence's DMB ISH itself.
    fence_adj: bool,
    /// The instruction before this one was RDTSC: an LFENCE after it (RDTSC; LFENCE, the
    /// idiom that keeps later instructions from starting before the read) is an ISB.
    prev_rdtsc: bool,
    /// MMX registers whose sign/exponent this run has already set to all ones (bits 0..7);
    /// with `Config::mmx_lazy`, bit 8 ([`mmx::STALE_SET`]): the run has set `X87::st_stale`.
    mmx_se: u16,
    /// YMM registers whose upper half generated code since the block entry (or the last helper
    /// call) has stored as zero, so VEX.128 writes need not store it again (translate/avx.rs).
    hi_zero: u16,
    /// Copies of YMM upper halves in v24..v31 (translate/avx.rs).
    yc: avx::YCache,
    /// `Config::maddubs_keep` (translate/avx.rs [`avx::MbKeep`]): what the last PMADDUBSW left
    /// in its scratch registers for the next one.
    mbk: Option<avx::MbKeep>,
    /// `Config::vra` + `Config::maddubs_keep`: 1-instruction lookahead for the next instruction
    /// in the main loop when it is a non-threaded, non-join VEX `Pmaddubsw` taking `Xmm(b)` as
    /// multiplier (`Some(b)`), else `None`.
    next_maddubs: Option<u8>,
    /// Debug guard (`Config::vra`): fast-path `(start_pos, live_phys_mask)` override after an MMX
    /// entry prologue + `warm_place` (so the guard scans the native body against the warm-head
    /// live mask rather than stopping at the prologue's cold helper `BL` or scanning `pool_reload`).
    #[cfg(debug_assertions)]
    vra_guard_start: Option<(usize, u32)>,
    /// Config::shuf_single: `xeq[d]` is the XMM register XMM d holds a copy of (its low 128
    /// bits), [`XEQ_NONE`] for none; a copy of a copy names the first one ([`Tr::xeq_note`]).
    xeq: [u8; 16],
    /// `Config::lazy_fault_flags`: intra-block `mov r32/r64, r32/r64` copy-alias table.
    /// `gpr_alias[d] = (s, width)` where `width` is `4` or `8` (`s == GALIAS_NONE` for none).
    gpr_alias: [(u8, u8); 16],
    /// Config::shuf_single or addr32_carry: the addresses where the copies and [`Tr::ad_carry`]
    /// are forgotten (sorted): every branch or call target the translation holds, every path's
    /// first instruction and every CALL's continuation.
    xjoin: Vec<u64>,
    /// `Config::avxq`'s AVXQ_DEFER: the current instruction leaves its upper-half writes in
    /// their pool registers (translate/avx.rs `Tr::st_hi`); set by [`Tr::one`] for the forms
    /// [`avx::keeps_dirty`] names, in the block's own pass only ([`Tr::ymain`]).
    ydefer: bool,
    /// `Config::mmxwb`: the current instruction's MMX writes stay unstored in their copies
    /// (translate/mmx.rs [`Tr::mm_keeps`]).
    mm_defer: bool,
    /// `Config::mmx_warm`: the block may take a warm loop head (translate/mmx.rs
    /// [`mmx::warm_loop_ok`]); the head's position after the first instruction's MMX run
    /// prologue, and its suspend check's CBNZ (to the entry's exit).
    mmx_warm_ok: bool,
    warm_head: Option<(usize, usize)>,
    /// `Config::mmx_loop`: the MMX copies this pass's warm head may assume (from the last
    /// pass's back edge), whether it can assume any (after an MMXR run entry, with no copy
    /// held), those it does assume (loaded on the cold path before it), and the copies at this
    /// pass's back edge to it.
    mm_head: Option<avx::YCache>,
    mm_ok: bool,
    warm_mm: Option<avx::YCache>,
    mm_back: Option<avx::YCache>,
    /// The block loop's own call of [`Tr::one`] (not a run's replay or second pass).
    ymain: bool,
    /// `Config::ycache_loop`: the copies this pass's loop head assumes, the head's position
    /// and its suspend check's CBNZ (to the entry's exit); the copies at the back edge; the
    /// YMM registers whose upper half this pass loaded from the state before writing it, and
    /// those it wrote.
    yc_head: Option<(avx::YCache, usize, usize)>,
    yc_back: Option<avx::YCache>,
    yc_read: u16,
    yc_written: u16,
    /// `Config::ywb` (translate/avx.rs): the state records of the unstored upper halves, each
    /// with the number of fault exits recorded before it (a fault exit stores the halves of the
    /// last record before it); and the block's YWB translation did not hold (translated again
    /// without).
    ymarks: Vec<(usize, u16, [u8; 16])>,
    ywb_failed: bool,
    /// `Config::mmxr`: the block's MMXR translation did not hold (translated again without);
    /// the current instruction began with MMX values unstored.
    mmxr_failed: bool,
    mmxr_start: bool,
    /// `Config::mmxr`: an MMX run entry's helper path (its B to patch), the copies the body
    /// left in the pool, where the body ended and the next instruction's address: a stub after
    /// the block reloads them and branches back.
    pool_reloads: Vec<(usize, avx::YCache, usize, u64)>,
    /// `Config::mmxr`: the current instruction is a run entry whose helper path rejoins
    /// through a reload stub: from this word (and this fault exit) on its code is the native
    /// path's.
    mmxr_body: Option<(usize, usize)>,
    /// `Config::ywb`: the current instruction began with upper halves unstored.
    ystart: bool,
    /// `Config::ywb`: the state record at the current instruction's bounds entry
    /// ([`Tr::ywb_at`]), the halves [`Tr::escape`]'s slow path stores.
    ystart_rec: (u16, [u8; 16]),
    /// `YCache::victim()` returned `None` during this pass: guest address of the exhausting
    /// instruction so `translate_with` discards this pass and retries it through the helper path.
    pool_exhausted: Option<u64>,
    /// Guest addresses forced to the helper path on retry after pool exhaustion.
    pool_helper: Vec<u64>,
    /// `Config::x87_zone_links` ([`Out::zone_entry`], [`Out::zone_x`]): where the code past
    /// the first instruction's zone switch starts, the exits left in a zone, and the branches
    /// back to this block's own entry from inside a zone (to the checked stub).
    zone_in: Option<usize>,
    zone_x: Vec<(u32, u32, Option<u32>)>,
    /// `Config::bcond_exact`: `(slot_off, bcond_off)` byte offsets of conditional exits whose
    /// `B.cond` branches directly to the slot word.
    bcond_slots: Vec<(u32, u32)>,
    zone_self: Vec<usize>,
    /// [`Config::carrier_on`] (NZCV-CARRIER): block edges carry the
    /// flags in host NZCV, PF's source in FRES and AF's in FS1 (bit 4 of FS1 ^ FRES).
    carrier: bool,
    /// NZCV-CARRIER: the code here has the flags in the carrier (converted for an edge by
    /// [`Tr::carrier_out`], or a block entry not saved yet): FOP and FS2 hold nothing, so an
    /// exit into Rust writes the carrier's record form first ([`Tr::exit_into_rust`]).
    carried: bool,
    /// CARRIER_REC (Config::carrier_rec, carried.rs): the flags kept in the carrier form across
    /// the instructions before the block's RET, made at this code offset.
    cform: Option<usize>,
    /// CARRIER_REC: a word wrote NZCV while the carrier form was kept (the translation goes
    /// again without STATEMAP).
    cform_broken: bool,
    /// CARRIER_REC: the entry's carrier kept as the carrier form up to this instruction, the
    /// first that writes every flag ([`Tr::carried_entry`]).
    cform_entry: Option<usize>,
    /// NZCV-CARRIER: the link slots reached with the flags in the carrier (their link requests
    /// write its record form).
    slots_c: Vec<usize>,
    /// NZCV-CARRIER: a register holding the carrier's NZCV that the slots of a block-ending
    /// branch put back (a parity condition's compare clobbered it).
    nz_back: Option<R>,
    /// The block reads flags before it writes them (a fault counts as a read under
    /// `Config::fault_flags`): false means entry flags are dead, so cold safe-point and stale
    /// exits write `FOP = MATERIALIZED`.
    entry_flags_live: bool,
    /// NZCV-CARRIER: the block reads flags before it writes them (its entry saves the carrier).
    entry_live: bool,
    /// Static per-instruction liveness: arithmetic flags are dead entering the current
    /// instruction (`Config::fault_flags`), so cold helper fallbacks and dead EC exits write
    /// `FOP = MATERIALIZED`.
    pub(super) flags_dead_in: bool,
    /// OPT-X64 CARRIER_EDGE_TRIM: a `ycache_loop`/`mmx_warm` self-loop whose body has no flag
    /// read, partial write, variable shift/rotate, or control transfer before its first unelided
    /// full-`ARITH` flag writer may keep a valid lazy record across the back edge.
    head_lazy_back: bool,
    /// OPT-X64 CARRIER_EDGE_TRIM: word index in `self.a.code` immediately after the most recent
    /// `carrier_save()` on the current straight-line path; cleared at every join/head/carrier_out.
    nzcv_live_from: Option<usize>,
    /// OPT-X64 CARRIER_EDGE_TRIM (Row 989 L1): debug-only record of every trimmed host-word window
    /// `(start, end)` where `msr nzcv, x7` was omitted at `end` because host `NZCV` was proven
    /// intact from `start` (`nzcv_live_from`). Checked structurally in [`Tr::finish`] after every
    /// branch and `ADR` is placed and patched.
    #[cfg(debug_assertions)]
    nzcv_trim_windows: Vec<(usize, usize)>,
    /// NZCV-CARRIER: the kind of the pending record [`Tr::f2_exit`] wrote for the next slot
    /// alone (`known` stays None on the paths that keep it pending).
    exit_known: Option<(u64, u8)>,
    /// NZCV-CARRIER: the producer kind whose flags host NZCV still holds at a link slot after a
    /// Jcc (its condition read them there): [`Tr::carrier_edge`] converts from it instead of
    /// comparing the record again.
    edge_held: Option<u64>,
    /// `Config::fp_exceptions`: the first source of a VEX packed MIN or MAX whose destination
    /// is another register (translate/avx.rs `lanes()`). The legacy translation reads it in
    /// place of the destination, which changes only at the operation's last instruction, so a
    /// trap at the compare finds the destination as before the instruction.
    lane_a: Option<V>,
    /// `Config::call_cont`: each call continuation's NOP word and the guest address after the
    /// call ([`Out::conts`]).
    conts: Vec<(usize, u64)>,
    /// `Config::ic_calls`, `ic_jumps`: the inline caches' sites, and as given to `Out::ics`.
    ics: Vec<IcSite>,
    out_ics: Vec<(u32, u32)>,
    out_ic_skips: Vec<(u32, u32)>,
    /// Config::call_lit: (LDR position, value) of the return-address literals, placed at the
    /// block's end.
    lits32: Vec<(usize, u32)>,
    /// A back edge to the block's own entry was emitted (`Tr::loop_back`, `Out::loops`).
    loops: bool,
    /// Where the last back edge branched (`Out::loop_head`).
    loop_head: Option<usize>,
    /// `Config::loop_steady`: this translation may give the self-loop body its steady copy.
    steady: bool,
    /// `Config::loop_steady`: the first body's back edge into the copy and the state the copy
    /// starts in.
    steady_in: Option<Steady>,
    /// `Config::loop_steady`: the copy's head (set while the copy is translated).
    steady_head: Option<usize>,
    /// `Config::loop_steady`: the copy ended in another state than it began in: the block is
    /// translated again without it.
    steady_failed: bool,
    /// `Config::loop_steady` with `Config::mmx_loop`: the MMX copies the steady copy's head
    /// assumes this pass (from the last pass's copy back edge), and those at the copy's back
    /// edge.
    steady_mm: Option<avx::YCache>,
    steady_back: Option<avx::YCache>,
    /// `Config::fallsb_f2`: the instruction being translated is a Jcc a superblock went on past
    /// whose taken side leaves through its own slot ([`Tr::fallsb_fork_jcc`]).
    fallsb_fork: bool,
    /// The entry check's branches to its exit (`Config::given_up_checks`, [`Tr::byte_check`]).
    stale: Vec<usize>,
    /// Deferred runs of float operations planned for this block, in order (translate/defer.rs).
    runs: Vec<defer::RunPlan>,
    /// The next of `runs` to begin.
    next_run: usize,
    /// The run whose first pass is being translated.
    defer: Option<defer::Live>,
    /// Runs translated, for their rollbacks and second passes ([`Tr::finish`]).
    deferred: Vec<defer::Done>,
    /// A run's translation did not hold (an interpreter helper inside it, or its passes ended
    /// in different translation states): the block is translated again without runs.
    defer_failed: bool,
    /// Screened x87 runs planned for this block (translate/x87run.rs), the next one, the one
    /// whose first pass is being translated, those translated, their slow paths' branches to
    /// the rollback (position, run), and a run whose translation did not hold (the block is
    /// translated again without them).
    x87_runs: Vec<(usize, usize)>,
    x87_next_run: usize,
    x87_scr: Option<x87run::Live>,
    x87_scr_done: Vec<x87run::Done>,
    x87_scr_slow: Vec<(usize, usize)>,
    x87_scr_failed: bool,
    /// `Config::x87_f64` (translate/x87f64.rs): the double runs planned for this block, the
    /// next one, the run whose per-op code is being translated (its end and the first pass's
    /// branches to the join) and the runs whose first pass is translated.
    x87_f64_runs: Vec<(usize, usize)>,
    x87_f64_next: usize,
    x87_f64_join: Option<(usize, Vec<usize>)>,
    x87_f64_done: Vec<x87f64::Done>,
    /// `Config::x87_static`: an instruction a forward deoptimization enters did not start in its
    /// run's translation state (the block is translated again without double runs).
    x87_static_failed: bool,
    /// `Config::x87_g1`: a run's integer code or translation state did not hold (the block is
    /// translated again without G1).
    x87_g1_failed: bool,
    /// `Config::x87_neon`: a pass's Jcc being translated (its side exit's index in the run's
    /// exit states): [`Tr::slot_body`] puts the branch to the exit's stub before the slot, and
    /// the branches so placed (position, exit state).
    x87_xit: Option<usize>,
    x87_xits: Vec<(usize, usize)>,
    /// `Config::x87_neon_zone`: the main loop left the x87 zone closed for the zone-free run
    /// starting at the current instruction ([`Tr::x87_f64_zone_free`]), whose per-op code opens it.
    x87_ez: bool,
    /// `Config::x87_neon`: a run holding a Jcc or FNSTSW set `x87_g1_failed` or
    /// `x87_static_failed` (the block goes again without NEON first)
    x87_neon_failed: bool,
    /// `Config::region_max`: the current instruction's place in its region (None outside
    /// regions), and the B.cond a fork into an out-of-line path left to be patched.
    rg: Option<RgInst>,
    rg_bc: Option<usize>,
    /// `Config::statemap` for this translation (off for single-step blocks and for the retry
    /// of a translation whose records broke the construction rule, statemap.rs `check`).
    sm: bool,
    /// `Config::statemap`: instructions made canonical at their start (a slow path's state point
    /// that a branch around it went past, statemap.rs `check`'s `eager`).
    sm_eager: Vec<u64>,
    /// Out::states.
    states: Vec<(u32, super::statemap::InsnState)>,
    /// Some record pushed into `states` came from a producer other than `Tr::carried_entry`.
    other_records: bool,
    /// Where `Tr::finish` began (out-of-line code follows).
    fin: u32,
    /// The bounds entry of the current instruction's start (`Tr::one`; state points follow it).
    insn_bound: usize,
    /// `Config::unit_cap` (translate/unit.rs): a unit's heads, forward branches and safe points.
    un: Option<unit::Emit>,
}

/// Second operand of a lazy-flags producer.
#[derive(Clone, Copy)]
enum Src {
    R(R),
    I(u64),
}

/// Debugging (`Config::interp_only`): `VMMATE_X86_HELPER_OPS=Add,Push/4,...` limits the
/// interpreter fallback to these mnemonics (`{op:?}/{size}` prefixes) to bisect JIT bugs.
fn helper_ops() -> &'static Vec<String> {
    static OPS: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    OPS.get_or_init(|| {
        std::env::var("VMMATE_X86_HELPER_OPS")
            .map(|v| {
                v.split(',')
                    .filter(|s| !s.is_empty())
                    .map(String::from)
                    .collect()
            })
            .unwrap_or_default()
    })
}

fn op_name(i: &Inst) -> String {
    format!("{:?}/{}", i.op, i.size)
}

/// A call translated as a direct native call: primary `(target, nb)`, `iat = Some(_)` when the
/// target must be compared at run time (`call reg` / `call [mem]`), an optional second guarded
/// target `alt` learned from an IC fill on the site's mismatch path, and `reads_in` (precomputed
/// once via [`direct_call_reads_in`] and shared by `flags_rw` and `Tr::one`'s `flags_dead_in`).
#[derive(Clone, Copy)]
struct DirectSite {
    target: u64,
    nb: super::native::NativeBind,
    iat: Option<u64>,
    alt: Option<(u64, super::native::NativeBind)>,
    reads_in: u64,
}

/// Arithmetic flags read at entry by direct native call site `d`: guarded indirect calls
/// (`d.iat.is_some()`) and `Config::fault_flags` preserve all arithmetic flags; an unguarded
/// `call rel32` reads whatever its target reads (`Jit::live_in(d.target, 2)`).
fn direct_call_reads_in(jit: &mut Jit, cfg: &Config, d: &DirectSite) -> u64 {
    if d.iat.is_some() || cfg.fault_flags {
        fl::ARITH
    } else {
        jit.live_in(d.target, 2)
    }
}

/// Is `i` an ordinary flat-segment 32-bit i386 indirect call (`call r32` or `call dword [mem]`)?
fn direct_ind_operand(i: &Inst) -> bool {
    i.op == Op::CallInd
        && match i.ops[0] {
            Operand::Gpr { size: 4, .. } => true,
            Operand::Mem(m) => m.seg == crate::decode::Seg::None && i.size == 4,
            _ => false,
        }
}

fn native_candidate(jit: &Jit, target: u64) -> Option<(u64, super::native::NativeBind)> {
    let nb = jit.native_at(target)?;
    (nb.window_matches(target) && thunk_ok(jit, &nb)).then_some((target, nb))
}

/// Whether `target` is an eligible i386 bound native entry for IC-driven guarded direct call
/// promotion (`Jit::maybe_ic_inline`).
pub(super) fn can_ic_direct_native(jit: &Jit, target: u64) -> bool {
    native_candidate(jit, target).is_some()
}

/// Is the operand of an indirect call one whose value comes from registers (`call reg`,
/// `call [reg+x]`), which [`direct_site`] predicts from the registers at the miss?
pub(crate) fn pred_operand(i: &Inst) -> bool {
    match i.ops[0] {
        Operand::Gpr { .. } => true,
        Operand::Mem(m) => m.base != NO_REG || m.index != NO_REG,
        _ => false,
    }
}

/// A call whose target is a bound native entry (i386): `call rel32` to it, `call
/// [abs32]` through a slot (an import address table entry) that holds it now, or `call
/// reg` whose register held it when the block was translated.
fn direct_site(jit: &Jit, i: &Inst) -> Option<DirectSite> {
    let (target, iat) = match (i.op, i.ops[0]) {
        (Op::Call, _) => (i.target, None),
        // `call reg` (compilers hoist an import's address into a register for repeated calls):
        // the register's value when the block was translated predicts the target; the
        // run-time compare below keeps it correct whatever the register holds
        (Op::CallInd, Operand::Gpr { num, size: 4 }) => {
            (jit.pred_gpr?[num as usize] & 0xffff_ffff, Some(0))
        }
        // `call [mem]`: an absolute slot (the IAT) as it is now, or one addressed through
        // registers (`call [ebp-x]`: a function pointer in a local) at the registers'
        // values when the block was translated; compared at run time either way
        (Op::CallInd, Operand::Mem(m)) if m.seg == crate::decode::Seg::None && i.size == 4 => {
            let reg = |r: u8| -> Option<u64> {
                if r == crate::decode::NO_REG {
                    Some(0)
                } else {
                    jit.pred_gpr.map(|g| g[r as usize & 15])
                }
            };
            let ea = reg(m.base)?
                .wrapping_add(reg(m.index)? << m.scale)
                .wrapping_add(m.disp as u64);
            let slot = ea & 0xffff_ffff;
            if super::code_avail(slot) < 4 {
                return None;
            }
            // probed readable above (a copy that faults anyway: no direct call)
            let v = u32::from_le_bytes(super::xcopy::read::<4>(slot)?) as u64;
            (v, Some(slot))
        }
        _ => return None,
    };
    let (target, nb) = native_candidate(jit, target)?;
    Some(DirectSite {
        target,
        nb,
        iat,
        alt: None,
        reads_in: fl::ARITH,
    })
}

/// [`direct_site`] extended with a transient IC-driven native hint (`IcInlHint::Native`) at `at`:
/// validates the retained primary guard (if any) and observed IC target as eligible bound native
/// entries, guarding both by their run-time value without requiring `pred_gpr`.
fn direct_site_at(
    jit: &Jit,
    at: u64,
    i: &Inst,
    hint: Option<(u64, Option<u64>, u64)>,
) -> Option<DirectSite> {
    let mut d = direct_site(jit, i);
    let Some((hint_site, hint_primary, hint_target)) = hint else {
        return d;
    };
    if at != hint_site || !direct_ind_operand(i) || !ic_site(&i.ops[0]) {
        return d;
    }
    for cand in [hint_primary, Some(hint_target)].into_iter().flatten() {
        if d.as_ref()
            .is_some_and(|s| s.target == cand || s.alt.is_some_and(|(a, _)| a == cand))
        {
            continue;
        }
        let Some((t, nb)) = native_candidate(jit, cand) else {
            continue;
        };
        match &mut d {
            None => {
                d = Some(DirectSite {
                    target: t,
                    nb,
                    iat: Some(0),
                    alt: None,
                    reads_in: fl::ARITH,
                });
            }
            Some(s) if s.alt.is_none() => {
                s.alt = Some((t, nb));
            }
            Some(_) => {}
        }
    }
    d
}

/// A binding of an import thunk applies only while its slot names the export it was bound to,
/// and that export is bound and unhooked. (The code emitted for it compares the slot with that
/// same bind-time export on every call, not with a value read here: no window between the two.)
fn thunk_ok(jit: &Jit, nb: &super::native::NativeBind) -> bool {
    let v = nb.thunk_expect;
    nb.thunk == 0
        || nb.thunk_slot_ok()
            && jit
                .native_at(v)
                .is_some_and(|t| t.thunk == 0 && t.window_matches(v))
}

/// Translate the block at `rip`, as code for address 0 (placed by [`Out::place`]).
/// [`Tr::xeq`]: no copy.
const XEQ_NONE: u8 = 0xff;
/// [`Tr::gpr_alias`]: no alias.
const GALIAS_NONE: u8 = 0xff;

pub(crate) fn translate(jit: &mut Jit, rip: u64) -> Result<Out, ()> {
    translate_tagged(jit, rip, super::profile::wall_tags_on())
}

/// The opcode class of a guest instruction for the cause tags ([`super::profile::class`]).
fn class_of(i: &Inst) -> u8 {
    match i.op {
        Op::X87(_) => class::X87,
        Op::Movs | Op::Stos | Op::Lods | Op::Cmps | Op::Scas => class::STRING,
        Op::Jcc
        | Op::Jmp
        | Op::JmpInd
        | Op::Call
        | Op::CallInd
        | Op::Ret
        | Op::Loop
        | Op::Loope
        | Op::Loopne
        | Op::Jrcxz
        | Op::Retf
        | Op::FarJmp
        | Op::FarCall => class::BRANCH,
        _ if crate::interp::mmx::is_mmx(i) => class::MMX,
        _ if i.vex != 0 => class::AVX,
        _ if crate::interp::touches_mxcsr(i.op)
            || i.ops.iter().any(|o| matches!(o, Operand::Xmm(_))) =>
        {
            class::SSE
        }
        _ => class::INT,
    }
}

thread_local! {
    /// The translations on this thread are `VMMATE_X86_TAGS_CHECK`'s extra ones: they bump no
    /// run counter (DEFER_*, X87_SCREEN_*), so tests counting runs see the placed translation.
    static UNCOUNTED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Mark this thread's translations as uncounted ([`UNCOUNTED`]) or counted again.
pub(crate) fn set_uncounted(on: bool) {
    UNCOUNTED.with(|u| u.set(on));
}

/// Whether this translation bumps the run counters.
fn counted() -> bool {
    !UNCOUNTED.with(|u| u.get())
}

/// [`translate`] with the cause tags recorded or not (`tags`): the code is the same either way
/// (`VMMATE_X86_TAGS_CHECK`, Jit::compile_inner).
pub(crate) fn translate_tagged(jit: &mut Jit, rip: u64, tags: bool) -> Result<Out, ()> {
    translate_with(jit, rip, tags, true, true)
}

/// `Config::loop_steady`'s loop shape, whatever the other switches say: the block of `insts` at
/// `rip` ends in a Jcc back to `rip` (not a threaded jump), holds at most [`LOOP_STEADY_MAX`]
/// instructions and no CALL or x87 instruction, runs without single-step, and its head is not
/// one tier 2 may take; `inl` (the block's CALLINL marks, empty when nothing is inlined) holds
/// only plain instructions. A YMM-copy loop head (`Config::ycache_loop`) is known only after a
/// pass of the translation, so the translation checks that itself (`Tr::steady`).
pub(crate) fn steady_candidate(
    jit: &Jit,
    cfg: &Config,
    rip: u64,
    insts: &[(u64, Inst, bool)],
    inl: &[Inl],
) -> bool {
    let Some((_, last, goes_on)) = insts.last() else {
        return false;
    };
    !goes_on
        && last.op == Op::Jcc
        && last.target == rip
        && insts.len() <= LOOP_STEADY_MAX
        && !insts
            .iter()
            .any(|(_, i, _)| matches!(i.op, Op::X87(_) | Op::Call | Op::CallInd))
        && !cfg.single_step
        && !jit.t2_head(rip)
        && inl.iter().all(|&l| l == Inl::Plain)
}

/// [`translate_with`] with blocks cut at `Config::max_block_insts` (`Jit::block_short`): the
/// retry of a long block given up for its size.
fn translate_short(
    jit: &mut Jit,
    rip: u64,
    tags: bool,
    units: bool,
    fallsb: bool,
) -> Result<Out, ()> {
    let was = std::mem::replace(&mut jit.block_short, true);
    let r = translate_with(jit, rip, tags, units, fallsb);
    jit.block_short = was;
    r
}

/// [`translate_with`] for a block given up because its code passed a short branch's reach:
/// at most `cap` guest instructions, with no function unit and no fall-through superblock.
fn translate_reach(jit: &mut Jit, rip: u64, tags: bool, cap: usize) -> Result<Out, ()> {
    let was = std::mem::replace(&mut jit.block_reach, cap);
    let r = translate_with(jit, rip, tags, false, false);
    jit.block_reach = was;
    r
}

/// Words of a link slot's stub in [`Tr::finish`] (its guest address, the link word and the
/// exit), for a long block's size bound: an upper estimate.
const LINK_STUB_BYTES: usize = 48;

/// [`Config::max_block_insts_simd`]: a long block goes on only while one of its last this many
/// instructions has a vector operand.
const BLOCK_SIMD_WINDOW: usize = 16;

/// [`Config::max_block_insts_simd`]'s host-code bound: a longer block whose code (tails and
/// link stubs included) passes it is translated again at `Config::max_block_insts`.
const BLOCK_HOST_MAX: usize = 32 << 10;

#[cfg(feature = "test-hooks")]
thread_local! {
    static BLOCK_HOST_MAX_TEST: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static FORCE_POOL_EXHAUST_AT: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

#[cfg(feature = "test-hooks")]
static POOL_EXHAUST_FALLBACKS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
#[cfg(feature = "test-hooks")]
static LAST_EXHAUST_SLOT0: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// Test hook: [`block_host_max`] on this thread (0: the default).
#[cfg(feature = "test-hooks")]
pub fn set_block_host_max(bytes: usize) {
    BLOCK_HOST_MAX_TEST.with(|c| c.set(bytes));
}

/// Test hook: force `YCache::victim` exhaustion on the first translation attempt of the guest
/// instruction at `rip` (0: disabled).
#[cfg(feature = "test-hooks")]
pub fn set_force_pool_exhaust_at(rip: u64) {
    FORCE_POOL_EXHAUST_AT.with(|c| c.set(rip));
}

/// Test hook: count of `translate_with` pool-exhaustion fallbacks taken.
#[cfg(feature = "test-hooks")]
pub fn pool_exhaust_fallbacks() -> u64 {
    POOL_EXHAUST_FALLBACKS.load(std::sync::atomic::Ordering::Relaxed)
}

/// Test hook: `(held[0], mm[0])` of slot 0 (`v18` under VRA) at the moment `set_force_pool_exhaust_at`
/// armed exhaustion on the target instruction.
#[cfg(feature = "test-hooks")]
pub fn last_exhaust_slot0() -> (u16, u8) {
    let raw = LAST_EXHAUST_SLOT0.load(std::sync::atomic::Ordering::Relaxed);
    (raw as u16, (raw >> 16) as u8)
}

/// [`BLOCK_HOST_MAX`] (or the test hook's value on this thread).
fn block_host_max() -> usize {
    #[cfg(feature = "test-hooks")]
    if let n @ 1.. = BLOCK_HOST_MAX_TEST.with(|c| c.get()) {
        return n;
    }
    BLOCK_HOST_MAX
}

/// Blocks translated past `Config::max_block_insts` (`Config::max_block_insts_simd`), and
/// those given up for their size or a branch out of reach and translated again at
/// `max_block_insts` (should stay about 0).
pub static BLOCK_LONG: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static BLOCK_LONG_GIVEUP: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Blocks given up because their code passed a short branch's reach, translated again with
/// half their instructions (should stay 0 outside diagnostic levers).
pub static BLOCK_REACH_GIVEUP: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The most guest instructions the block decoded so far as `insts` may hold
/// (`Config::max_block_insts_simd`, OPT-X64 BLOCKSIMD): past `Config::max_block_insts` only
/// while one of its last [`BLOCK_SIMD_WINDOW`] instructions has a vector operand (VEX, XMM)
/// and it holds no x87 instruction (the x87 guards' TBZ reach) and no call (a CALLINL site
/// measures a short leaf's room against `max_block_insts`; a big leaf brings its own budget,
/// `Config::call_inline_big`); never under single steps, block tracing
/// or instruction counting. Otherwise `Config::max_block_insts`. `plain`: no instruction of
/// `insts` is [`ends_long`] (the decode loop keeps it as it goes).
pub(crate) fn block_cap(cfg: &Config, insts: &[(u64, Inst, bool)], plain: bool) -> usize {
    let cap = cfg.max_block_insts;
    let long = cfg.max_block_insts_simd.min(super::BLOCK_SIMD_MAX);
    if insts.len() < cap
        || long <= cap
        || cfg.single_step
        || cfg.trace_blocks
        || cfg.count_insns
        || cfg.interp_only
    {
        return cap;
    }
    let vector = |i: &Inst| i.vex != 0 || i.ops.iter().any(|o| matches!(o, Operand::Xmm(_)));
    let simd = insts[insts.len().saturating_sub(BLOCK_SIMD_WINDOW)..]
        .iter()
        .any(|(_, i, threaded)| !threaded && vector(i));
    if simd && plain { long } else { cap }
}

/// An instruction that keeps its block at `Config::max_block_insts` ([`block_cap`]): x87 or a
/// call.
fn ends_long(i: &Inst) -> bool {
    matches!(i.op, Op::X87(_) | Op::Call | Op::CallInd)
}

/// Whether a translation of `rip` must check its guest bytes at entry (`Config::given_up_checks`
/// or an untracked-page retry, `Jit::check_untracked`).
pub(super) fn must_check(jit: &Jit, rip: u64) -> bool {
    !jit.cfg.single_step
        && (jit.check_untracked
            || jit.cfg.given_up_checks
                && (jit.check_all || jit.cfg.check_every_block || super::smc::given_up_inst(rip)))
}

/// [`translate_tagged`], with a function unit formed at `rip` where `units` and
/// `Config::unit_cap` allow (a unit whose host code passes [`unit::host_max`] is translated
/// again without one), and a fall-through superblock where `fallsb` and `Config::fallsb` allow
/// (one that is a LOOPSTEADY candidate is translated again without: [`steady_candidate`]).
fn translate_with(
    jit: &mut Jit,
    rip: u64,
    tags: bool,
    units: bool,
    fallsb: bool,
) -> Result<Out, ()> {
    let harena0 = jit.harena.len();
    let ahead0 = jit.ahead.len();
    // (the cache's notes of what the extent depends on, as a translation again finds them)
    let dry0 = (jit.dry_reads.len(), jit.dry_bytes.len(), jit.dry_limited);
    let mut cfg = jit.cfg;
    // (a block that must check its bytes is never the inline stub, which cannot)
    // (or a retry for a page writable with no smc slot, Jit::check_untracked: SIG2)
    let must_check = must_check(jit, rip);
    // (Config::check_keeps_inline_stubs: a stub that must check only because every block does
    // stays inline, unchecked)
    let stub_ok = !must_check
        || cfg.check_keeps_inline_stubs
            && !jit.check_all
            && !jit.check_untracked
            && !super::smc::given_up_inst(rip);
    if cfg.inline_ec
        && stub_ok
        && let Some(ec) = jit.syscall_stub_target(rip)
    {
        // ntdll's x64 syscall stub: call the ARM64EC system-call function it stands for
        // (arm64ec_syscalls[N]) through its entry thunk; [RSP] is the caller's return address.
        let mut a = Asm::new();
        let hrelocs = vec![(a.pos() as u32, HostRel::SyscallEc(rip))];
        a.mov_imm_fixed(X16, ec.wrapping_add(jit.perturb_salt));
        let mut relocs = Vec::new();
        reloc(&mut a, &mut relocs, false, jit.stubs.ec_call);
        // the stub's bytes (its system-call number among them) for the block's hash
        let b = super::xcopy::read::<24>(rip).ok_or(())?;
        if jit.track_reads {
            jit.read_note(rip, &b);
        }
        let mut hash = CodeHash::new();
        hash.inst(rip, &b);
        #[cfg(feature = "test-hooks")]
        let fin = (a.code.len() * 4) as u32;
        return Ok(Out {
            code: a.code,
            #[cfg(feature = "test-hooks")]
            fin,
            ninsts: 1,
            nhelpers: 0,
            flags_calls: false,
            guest_lo: rip,
            guest_end: rip + 24,
            bounds: vec![(0, rip)],
            states: Vec::new(),
            other_records: false,
            deps: Vec::new(),
            body: None,
            hash: hash.0,
            hashed: hash.1,
            relocs,
            hrelocs,
            slots: Vec::new(),
            grelocs: (!cfg.bits32).then(Vec::new),
            tags: if tags {
                vec![(0, cause::NATIVE, class::BRANCH)]
            } else {
                Vec::new()
            },
            zone_entry: None,
            zone_x: Vec::new(),
            bcond_slots: Vec::new(),
            conts: Vec::new(),
            ics: Vec::new(),
            ic_skips: Vec::new(),
            loops: false,
            pure_ret_leaf: false,
            loop_head: None,
            checked: false,
            region: false,
            unit: false,
            inl_big: Vec::new(),
            ic_inl_used: false,
            dead_check_end: 0,
        });
    }
    // a native implementation bound here (i386, H1/H2): called first while the entry window
    // still holds the bytes it was bound to
    let native = if cfg.bits32 && !cfg.single_step {
        jit.native_at(rip)
            .filter(|b| b.window_matches(rip) && thunk_ok(jit, b))
    } else {
        None
    };
    if native.is_some() && jit.track_reads {
        // the entry window the binding was matched against
        jit.read_note_copy(rip.saturating_sub(super::native::WINDOW_PRE), 16);
        if native.is_some_and(|b| b.thunk != 0) {
            // an import thunk's binding holds by `thunk_ok`: its slot and the export it names
            // (another image's window and binding), which the cache's byte runs and per-image
            // digests do not cover: such a block is never saved
            jit.dry_bad = true;
        }
    }
    // Config::given_up_checks: code in a page whose writes no longer fault checks its bytes at
    // entry; every entry must pass the check, so nothing enters the block past its start (no
    // call continuations, loop heads or x87 zone entries)
    let checked = must_check;
    // (Config::max_block_insts_simd: an entry-checked block, a native entry and the retry of a
    // long block too large stop at max_block_insts)
    if checked || native.is_some() || jit.block_short || jit.block_reach != 0 {
        cfg.max_block_insts_simd = 0;
    }
    if jit.block_short {
        cfg.call_inline_big = 0;
        cfg.call_inline_tail = false;
    }
    if jit.block_reach != 0 {
        cfg.max_block_insts = cfg.max_block_insts.min(jit.block_reach);
        cfg.region_max = cfg.region_max.min(jit.block_reach);
        cfg.call_inline_big = 0;
        cfg.call_inline_tail = false;
    }
    if checked {
        cfg.call_cont = false;
        cfg.ycache_loop = false;
        cfg.x87_zone_links = false;
        cfg.mmx_warm = false;
    }
    // SPIN-THREADS (Config::spinwait, jit/spinwait.rs): a poll loop's entry is a plain block
    // that calls the helper at each entry: no region, unit or tier 2, and no loop head past
    // the entry, whose back edges would skip the call. Translations from elsewhere stop at the
    // poll loops in the bytes after their entry. (Never saved: the decision read the callee.)
    let spin_on = cfg.spinwait && !cfg.single_step && !cfg.interp_only && !checked;
    let spin = spin_on && native.is_none() && jit.spin_head(rip, cfg.bits32);
    if spin {
        cfg.tier2 = 0;
        cfg.ycache_loop = false;
        cfg.max_block_insts_simd = 0;
        if jit.track_reads {
            jit.dry_bad = true;
        }
    } else if spin_on {
        for t in super::spinwait::scan(&super::spinwait::guest_bytes(rip), rip, rip) {
            jit.spin_head(t, cfg.bits32);
        }
    }
    // (address, length, bytes) of each instruction, for the entry check
    let mut check: Vec<(u64, u8, [u8; 16])> = Vec::new();
    let pool = cfg.xlate_pool;
    let mut insts: Vec<(u64, Inst, bool)> = pooled(pool, &mut jit.xscr.insts);
    let mut hash = CodeHash::with(pooled(pool, &mut jit.xscr.hashed));
    if let Some(nb) = &native {
        // the entry window the binding was matched against: rechecked after the protection
        // with the instructions (Jit::publish: a write landing in between)
        hash_window(&mut hash, rip.saturating_sub(super::native::WINDOW_PRE), nb);
    }
    let mut win = super::xcopy::Window::default();
    // calls translated as direct native calls (decided once, here); the block goes on after
    // them (Config::direct_continue)
    let mut direct: Vec<(u64, DirectSite)> = Vec::new();
    let mut addr = rip;
    let (mut lo, mut hi) = (rip, rip);
    // Pages known readable (guest code may end at an unmapped page; probe before decoding).
    let probe = fault::guest_faults_on();
    let mut ok_pages = [u64::MAX; 2];
    let mut exec_page = u64::MAX;
    // Config::nzcv_into_jcc: the block went on after a Jcc, and goes on only into another Jcc
    let mut jcc_chain = false;
    // Config::region_max (docs/designs/x86-region-tier1.md): the translation goes on after a
    // Jcc (a fork), whose taken target becomes the entry, a path of its own or a side exit.
    // Until the first fork the decode is the block's own. (Not for an entry-checked block,
    // every entry of which must pass the check, nor at a head tier 2 can take, which wants its
    // loop's back-edge slots: Jit::t2_head.) Only in a mapped
    // PE image (Jit::in_image): never in code a JIT wrote into anonymous memory.
    let ic_inl_hint = jit.ic_inl_hint;
    if ic_inl_hint.is_some() && jit.track_reads {
        // Speculative monomorphic IC target is process-specific: never persisted to TC.
        jit.dry_bad = true;
    }
    let mut region_on = cfg.region_max > 0
        && !cfg.single_step
        && !checked
        && !spin
        && !cfg.interp_only
        && native.is_none()
        && ic_inl_hint.is_none()
        && !jit.t2_head(rip);
    if region_on && !jit.in_image(rip) {
        region_on = false;
        if counted() {
            REGION_OFF_IMAGE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }
    // ... and only at a loop head: a region at every entry copies the code after it into each
    // translation that reaches it (node.exe's embedded V8 builtins under Octane: 7x the guest
    // instructions translated), while a region gains only where it closes a loop
    if region_on && !loops_to(rip, cfg.bits32) {
        region_on = false;
        if counted() {
            REGION_NO_LOOP.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }
    let region_cap = cfg
        .region_max
        .min(super::REGION_MAX)
        .max(cfg.max_block_insts);
    // Config::fallsb (docs/designs/x86-fallsb.md): at every address the translation goes on
    // after a Jcc whose taken side leaves it, as after a Jcc of nzcv_into_jcc's chains (each
    // taken edge a link slot, no copy of anything), up to the block's cap; with
    // Config::fallsb_back also after a Jcc back to the entry once it went on past another (a back
    // edge inside the translation, not at a head tier 2 can take, which wants its back-edge
    // slots). Before a region's first fork only. `fell`: the Jccs it went on after, `backs` the
    // back edges among them.
    let mut fallsb_on = fallsb
        && cfg.fallsb
        && cfg.nzcv_into_jcc
        && !cfg.single_step
        && !checked
        && !spin
        && !cfg.interp_only
        && native.is_none();
    // (Config::fallsb_churn, not where code is rewritten often)
    let image = fallsb_on && cfg.fallsb_churn && jit.in_image(rip);
    if fallsb_on && !jit.fallsb_quiet(rip, image) {
        fallsb_on = false;
        // (the extent depends on this run's rewrites, not on the bytes: tc)
        jit.dry_limited = true;
        if counted() {
            FALLSB_CHURN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }
    // (... and outside a mapped image, where the code cache fills with it, a superblock ends at
    // its joins and loop heads instead of copying the code after them into each translation
    // that reaches it; image code keeps the shape it had, as box64's BIGBLOCK=2 does in ELF
    // memory alone)
    let tight = fallsb_on && cfg.fallsb_churn && !image;
    let back_on = fallsb_on && cfg.fallsb_back && !jit.t2_head(rip);
    let (mut fell, mut backs) = (0usize, 0usize);
    // (Config::fallsb_f2: the Jccs it went on after whose taken side leaves, by instruction)
    let mut fallen: Vec<usize> = Vec::new();
    // (Config::fallsb_churn, the targets (but the entry) of the Jccs it went on after,
    // where it ends outside images: a join has one translation that both of its edges enter, not a
    // copy of the code after it in each)
    let mut joins: Vec<u64> = Vec::new();
    // the paths' first instructions and where each stopped; the forks (by instruction); the
    // taken targets waiting for a path; an instruction no region holds came before the first
    // fork (the translation stays a block)
    let mut seg_start: Vec<usize> = pooled(pool, &mut jit.xscr.seg_start);
    seg_start.push(0);
    let mut seg_end: Vec<u64> = Vec::new();
    let mut forks: Vec<(usize, Taken)> = Vec::new();
    let mut pending: std::collections::VecDeque<(usize, u64)> = Default::default();
    let mut region_off = false;
    // Config::unit_cap (translate/unit.rs): the function unit at this entry, its blocks decoded
    // and laid out as the translation's segments; none formed, a block or region as before
    // (Config::call_inline_unit, CALLINL-U: the unit holds short leaf callees, translate/unit.rs;
    // the gate below keeps single steps, entry checks, poll loops and native entries out, and
    // staging translations form no unit)
    let inl_unit = cfg.call_inline_unit && !super::probe::any();
    let unit = (units
        && cfg.unit_cap > 0
        && !cfg.single_step
        && !checked
        && !spin
        && !cfg.interp_only
        && native.is_none()
        && ic_inl_hint.is_none()
        && (!jit.unit_hot || jit.unit_now))
        .then(|| unit::form(jit, rip, inl_unit))
        .flatten()
        // (SPIN-THREADS: a poll loop past the bytes scanned above, inside the unit: none, the
        // translation is a block or region that stops there)
        .filter(|u| {
            !spin_on
                || !u.insts.iter().any(|&(a, i, _)| {
                    matches!(i.op, Op::Jcc | Op::Jmp)
                        && i.target <= a
                        && i.target != rip
                        && jit.spin_head(i.target, cfg.bits32)
                })
        });
    if let Some(u) = &unit {
        for (k, &(a, i, _)) in u.insts.iter().enumerate() {
            hash.inst(a, &u.bytes[k][..i.len as usize]);
        }
        insts.clear();
        insts.extend_from_slice(&u.insts);
        (lo, hi) = (u.lo, u.hi);
        seg_start.clear();
        seg_start.extend_from_slice(&u.seg_start);
        seg_end = u.seg_end.clone();
        // (never saved: its record could not carry the blocks)
        if jit.track_reads {
            jit.dry_bad = true;
        }
    }
    // Config::call_inline (CALLINL, tier 1 only): the inlined CALLs and their callees' RETs,
    // by index
    let inl_on = cfg.call_inline
        && !cfg.single_step
        && !cfg.interp_only
        && !checked
        && !spin
        && !region_on
        && unit.is_none()
        && native.is_none()
        && !jit.ahead_exec
        && !super::probe::any();
    let ic_inl_leaf = match ic_inl_hint {
        Some(super::ic::IcInlHint::Leaf {
            call_rip,
            target,
            deopt_slot,
        }) => Some((call_rip, target, deopt_slot)),
        _ => None,
    };
    let ic_inl_gate = cfg.ic_callinl
        && cfg.ic_calls
        && cfg.link
        && !cfg.single_step
        && !cfg.interp_only
        && !checked
        && !spin
        && !region_on
        && unit.is_none()
        && native.is_none()
        && !jit.ahead_exec
        && !super::probe::any();
    let ic_inl_on = ic_inl_leaf.is_some() && ic_inl_gate;
    let ic_native_hint = match ic_inl_hint {
        Some(super::ic::IcInlHint::Native {
            call_rip,
            primary,
            target,
        }) if ic_inl_gate && cfg.bits32 && cfg.direct_native => Some((call_rip, primary, target)),
        _ => None,
    };
    let mut inl_sites: Vec<(usize, usize)> = Vec::new();
    let mut ic_inl_sites: Vec<(usize, usize, u64, Option<u32>)> = Vec::new();
    // (Config::call_inline_big: the big leaves among them, by address, and their total guest
    // instruction count for Config::call_inline_tail)
    let mut inl_big: Vec<u64> = Vec::new();
    let mut inl_big_len: usize = 0;
    // (Config::call_inline_unit: the unit's own, translate/unit.rs inline_leaves)
    if let Some(u) = &unit {
        inl_sites.clone_from(&u.inl);
        inl_big.clone_from(&u.inl_big);
    }
    // (Config::max_block_insts_simd: no instruction decoded so far, up to `plain_seen`, is
    // block_cap's `ends_long`)
    let (mut plain, mut plain_seen) = (true, 0);
    'paths: loop {
        if unit.is_some() {
            break;
        }
        loop {
            plain = plain && !insts[plain_seen..].iter().any(|(_, i, _)| ends_long(i));
            plain_seen = insts.len();
            let own = if cfg.call_inline_tail {
                insts.len() - inl_big_len
            } else {
                insts.len()
            };
            if own
                >= if forks.is_empty() {
                    block_cap(&cfg, &insts, plain)
                } else {
                    region_cap
                }
                || (addr != rip
                    && (jit.is_exit(addr)
                        || jit.native_at(addr).is_some()
                        || spin_on && jit.spin_heads.contains(&addr)))
                // (Config::call_inline / ic_callinl: an inlined callee may lie after its call: the
                // block stops at code it holds)
                || (!inl_sites.is_empty() || !ic_inl_sites.is_empty())
                    && insts
                        .iter()
                        .any(|(a, i, _)| (*a..*a + i.len as u64).contains(&addr))
            {
                break;
            }
            // (a path ends at an address it holds already: `Tr::at_end` tells its last
            // instruction by its place; as does a superblock, Config::fallsb)
            if (!forks.is_empty() || fell > 0)
                && insts[seg_start[seg_start.len() - 1]..]
                    .iter()
                    .any(|x| x.0 == addr)
            {
                break;
            }
            if tight && fell > 0 && joins.contains(&addr) {
                break;
            }
            let mut avail = decode::MAX_LEN;
            if probe {
                let (p0, p1) = (addr >> 12, (addr + decode::MAX_LEN as u64 - 1) >> 12);
                if !ok_pages.contains(&p0) || !ok_pages.contains(&p1) {
                    // code may end right before an unreadable page: decode from what is there
                    avail = code_avail(addr);
                    if avail == 0 {
                        if insts.is_empty() {
                            return Err(());
                        }
                        break;
                    }
                    if avail == decode::MAX_LEN {
                        ok_pages = [p0, p1];
                    }
                }
            }
            // a copy (xcopy: the code may go away under the translation); a copy that faults
            // ends the block there, as unreadable code does
            let mut buf = [0u8; 16];
            match win.bytes(addr, avail) {
                Some(b) => buf[..avail].copy_from_slice(b),
                None => {
                    if insts.is_empty() {
                        return Err(());
                    }
                    break;
                }
            }
            match decode::decode_mode(&buf[..avail], addr, cfg.bits32) {
                Ok(i) => {
                    // (the previous Jcc ends the block after all; the block's extent depends on
                    // these bytes: tc)
                    if jcc_chain && i.op != Op::Jcc {
                        if jit.track_reads {
                            jit.read_note(addr, &buf[..i.len as usize]);
                        }
                        break;
                    }
                    // Config::call_inline_tail: after inlining a big leaf, continue
                    // through the caller's post-Inl::Ret tail (own < max_block_insts), but stop
                    // before another CALL/CALLIND (at most one big leaf per block, and a second
                    // call to the same leaf gets its own block and inlines too) or WIDE_PAGES/2.
                    if cfg.call_inline_tail
                        && !inl_big.is_empty()
                        && (matches!(i.op, Op::Call | Op::CallInd)
                            || (hi.max(addr + i.len as u64) - 1) / 4096 - lo.min(addr) / 4096
                                >= super::WIDE_PAGES / 2)
                    {
                        if jit.track_reads {
                            jit.read_note(addr, &buf[..i.len as usize]);
                        }
                        break;
                    }
                    // what a region or superblock does not hold (x87 zones, MMX runs, POPF's trap
                    // check, i386 direct native calls): before the first fork (or Jcc gone on
                    // after) the translation stays a block; after it the path stops before it,
                    // and links to it
                    if (region_on || fallsb_on)
                        && !region_off
                        && (matches!(i.op, Op::X87(_) | Op::Popf)
                            || crate::interp::mmx::is_mmx(&i)
                            || matches!(i.op, Op::Call | Op::CallInd)
                                && cfg.bits32
                                && cfg.direct_native
                                && direct_site_at(jit, addr, &i, ic_native_hint).is_some())
                    {
                        if !forks.is_empty() || fell > 0 {
                            break;
                        }
                        region_off = true;
                    }
                    // Execute permission (DEP, guard pages): only code on verified pages is
                    // translated; the dispatcher asks about the others.
                    let last = addr + i.len as u64 - 1;
                    if exec_page != addr >> 12 || last >> 12 != addr >> 12 {
                        // (a staging translator, its records' pages are checked at load)
                        let verified = |a: u64| jit.ahead_exec || super::exec::verified(a);
                        let need = if !verified(addr) {
                            Some(addr)
                        } else if !verified(last) {
                            Some(last & !0xfff)
                        } else {
                            None
                        };
                        if let Some(p) = need {
                            if insts.is_empty() {
                                jit.need_verify = Some(p);
                                return Err(());
                            }
                            // (the block's extent depends on what is verified now: tc)
                            jit.dry_limited = true;
                            break;
                        }
                        exec_page = addr >> 12;
                    }
                    // (a page given up past this block's own: the block ends before it, as the
                    // entry check covers only blocks translated with it)
                    if cfg.given_up_checks
                        && !checked
                        && !insts.is_empty()
                        && super::smc::given_up_inst(addr)
                    {
                        break;
                    }
                    lo = lo.min(addr);
                    hi = hi.max(addr + i.len as u64);
                    // Thread through an unconditional jump to code not yet in this block. (The
                    // target's page asked once: the verified set is lossy and filled by other
                    // threads, and the cache's `dry_limited` must see the same answer.)
                    let target_verified =
                        i.op == Op::Jmp && (jit.ahead_exec || super::exec::verified(i.target));
                    let thread = i.op == Op::Jmp
                    && cfg.thread_jumps
                    && !jit.is_exit(i.target)
                    && jit.native_at(i.target).is_none()
                    && target_verified
                    && !insts.iter().any(|(a, _, _)| *a == i.target)
                    && i.target != rip
                    // (Config::fallsb_churn: a join ends a superblock, so it links there)
                    && !(tight && fell > 0 && joins.contains(&i.target))
                    // not far away: a block spanning many pages is checked on every
                    // invalidation (Jit::wide); a chained branch costs about as much
                    && (hi.max(i.target + 16) - 1) / 4096 - lo.min(i.target) / 4096
                        < super::WIDE_PAGES / 2;
                    hash.inst(addr, &buf[..i.len as usize]);
                    if checked {
                        check.push((addr, i.len, buf));
                    }
                    if jit.track_reads {
                        jit.read_note(addr, &buf[..i.len as usize]);
                        if !thread && i.op == Op::Jmp && !target_verified {
                            jit.dry_limited = true;
                        }
                    }
                    insts.push((addr, i, thread));
                    if thread {
                        addr = i.target;
                        continue;
                    }
                    let at = addr;
                    addr += i.len as u64;
                    // Config::given_up_checks: a store on a given-up page does not fault, so one
                    // into this block's own bytes (ahead, or behind a jump followed above) would
                    // leave the rest of the block running what it was translated from. The block
                    // ends after every instruction that can write memory; what follows is a block
                    // of its own, translated after the store or entered through its entry check.
                    // Behind the switch alone: SIG2's entry-checked retry for an untracked writable
                    // page (`Jit::check_untracked`, on by default) has the same hole and keeps its
                    // blocks whole without the switch.
                    let split = checked && cfg.given_up_checks && crate::interp::may_store(&i);
                    // (a staging translation has no registers: a call a guest translation would
                    // predict from them is noted, and the block is left to the guest; XA2)
                    if jit.ahead_exec
                        && i.op == Op::CallInd
                        && cfg.bits32
                        && cfg.direct_native
                        && jit.pred_gpr.is_none()
                        && pred_operand(&i)
                        && !matches!(i.ops[0], Operand::Mem(m) if m.seg != Seg::None)
                    {
                        jit.ahead_pred = true;
                    }
                    if matches!(i.op, Op::Call | Op::CallInd)
                        && cfg.bits32
                        && cfg.direct_native
                        && let Some(d) = direct_site_at(jit, at, &i, ic_native_hint)
                    {
                        // (as the entry window above: the callee's window, rechecked after the
                        // protection)
                        hash_window(
                            &mut hash,
                            d.target.saturating_sub(super::native::WINDOW_PRE),
                            &d.nb,
                        );
                        if let Some((t2, nb2)) = d.alt {
                            hash_window(
                                &mut hash,
                                t2.saturating_sub(super::native::WINDOW_PRE),
                                &nb2,
                            );
                        }
                        if jit.track_reads {
                            // the entry window the binding was matched against
                            jit.read_note_copy(
                                d.target.saturating_sub(super::native::WINDOW_PRE),
                                16,
                            );
                            if d.nb.thunk != 0 {
                                // `thunk_ok` (as at a block entry): not saved
                                jit.dry_bad = true;
                            }
                            if let Some((t2, nb2)) = d.alt {
                                jit.read_note_copy(
                                    t2.saturating_sub(super::native::WINDOW_PRE),
                                    16,
                                );
                                if nb2.thunk != 0 {
                                    jit.dry_bad = true;
                                }
                            }
                        }
                        if jit.track_reads && pred_operand(&i) {
                            jit.dry_pred = true;
                        }
                        direct.push((at, d));
                        if cfg.direct_continue && !split {
                            continue;
                        }
                        // (`VMMATE_X86_NDLL_DIRECT_CONT=0` ends the block here, call_cont or not)
                        break;
                    }
                    // `call $+5` (the address-of-self idiom, popped right after): a push
                    // (x86-emulator.md 10.47)
                    if cfg.call_next
                        && !cfg.single_step
                        && !split
                        && i.op == Op::Call
                        && i.target == addr
                    {
                        continue;
                    }
                    // Config::call_inline: a short leaf callee goes into the block after its
                    // CALL (its budget taken whole), and the block goes on after its RET; a big
                    // leaf (Config::call_inline_big) has a budget of its own, and the block ends
                    // after its RET only when it overflowed the room (the cap check below)
                    if inl_on
                        && i.op == Op::Call
                        && i.target != addr
                        && let Some((body, big)) = inl_leaf(
                            jit,
                            &cfg,
                            &mut win,
                            &mut ok_pages,
                            &insts,
                            i.target,
                            cfg.max_block_insts.saturating_sub(insts.len()),
                            cfg.call_inline_big as usize,
                            (lo, hi),
                            spin_on,
                        )
                    {
                        if big {
                            inl_big.push(i.target);
                            inl_big_len += body.len();
                        }
                        let kc = insts.len() - 1;
                        for (a, j, b) in body {
                            hash.inst(a, &b[..j.len as usize]);
                            lo = lo.min(a);
                            hi = hi.max(a + j.len as u64);
                            insts.push((a, j, false));
                        }
                        inl_sites.push((kc, insts.len() - 1));
                        continue;
                    }
                    // Config::ic_callinl: guarded monomorphic-IC leaf inline,
                    // reusing `inl_leaf` without forking CALLINL. Far leaves (e.g. a callee
                    // 38 pages away, > WIDE_PAGES/2) register their exact
                    // byte range in `jit.ahead` (protected and covered by `Block::ahead` for SMC)
                    // instead of widening `guest_lo..guest_end`.
                    if ic_inl_on
                        && i.op == Op::CallInd
                        && ic_site(&i.ops[0])
                        && let Some((hint_site, hint_target, hint_slot)) = ic_inl_leaf
                        && at == hint_site
                        && hint_target != rip
                        && let Some((body, _)) = inl_leaf(
                            jit,
                            &cfg,
                            &mut win,
                            &mut ok_pages,
                            &insts,
                            hint_target,
                            cfg.max_block_insts.saturating_sub(insts.len()),
                            0,
                            (hint_target, hint_target.saturating_add(1)),
                            spin_on,
                        )
                    {
                        let leaf_lo = body.iter().map(|(a, _, _)| *a).min().unwrap_or(hint_target);
                        let leaf_hi = body
                            .iter()
                            .map(|(a, j, _)| *a + j.len as u64)
                            .max()
                            .unwrap_or(hint_target);
                        let near = (hi.max(leaf_hi) - 1) / 4096 - lo.min(leaf_lo) / 4096
                            < super::WIDE_PAGES / 2;
                        let far_ok = near || ic_far_leaf_ok(jit, &body);
                        if far_ok {
                            let kc = insts.len() - 1;
                            for (a, j, b) in body {
                                hash.inst(a, &b[..j.len as usize]);
                                insts.push((a, j, false));
                            }
                            if near {
                                lo = lo.min(leaf_lo);
                                hi = hi.max(leaf_hi);
                            } else {
                                jit.ahead.push((leaf_lo, leaf_hi));
                            }
                            ic_inl_sites.push((kc, insts.len() - 1, hint_target, hint_slot));
                            continue;
                        }
                    }
                    // the block goes on after a guest call: the callee returns into it (through the
                    // ring) instead of into a link to the next block (x86-emulator.md 10.47)
                    if cfg.call_cont
                        && !cfg.single_step
                        && match i.op {
                            Op::Call => !(cfg.inline_ec && jit.is_native(i.target)),
                            Op::CallInd => true,
                            _ => false,
                        }
                    {
                        continue;
                    }
                    // a region's fork (Config::region_max): the path goes on; the taken target is
                    // a path of the region (forward, near the entry, as threading allows) or a
                    // side exit. (A back edge to the entry ends its path, as it ends a block:
                    // what follows a loop is not copied into every path, and a self-loop block
                    // stays what it is. A region starts at a fork into a path: before it, a Jcc
                    // whose taken side would leave ends the translation as it ends a block, so a
                    // translation without a path is the switch-off block and is persisted.)
                    let t = i.target;
                    let path = region_on
                        && !region_off
                        && i.op == Op::Jcc
                        && t != rip
                        && insts.len() + 1 < region_cap
                        && t > at
                        && t > rip
                        && t - rip < REGION_WINDOW
                        && pending.len() + seg_start.len() < REGION_PATHS_MAX
                        && !jit.is_exit(t)
                        && jit.native_at(t).is_none()
                        && (jit.ahead_exec || super::exec::verified(t))
                        && (hi.max(t + 16) - 1) / 4096 - lo.min(t) / 4096 < super::WIDE_PAGES / 2;
                    if region_on
                        && !region_off
                        && i.op == Op::Jcc
                        && t != rip
                        && insts.len() + 1 < region_cap
                        && (path || !forks.is_empty())
                    {
                        let taken = if path {
                            pending.push_back((insts.len() - 1, t));
                            Taken::Path(usize::MAX)
                        } else {
                            Taken::Exit
                        };
                        forks.push((insts.len() - 1, taken));
                        jcc_chain = false;
                        continue;
                    }
                    // Config::fallsb: a superblock goes on after the Jcc (its fall-through one it
                    // does not hold yet; Config::fallsb_churn outside images: no join, never
                    // after a back edge into itself past its entry, whose loop head is a
                    // translation of its own that goes on after the loop, nor after a Jcc to its
                    // own fall-through)
                    if fallsb_on
                        && !region_off
                        && forks.is_empty()
                        && i.op == Op::Jcc
                        && (t != rip || back_on && fell > 0)
                        && insts.len() + 1 < cfg.max_block_insts
                        && !insts.iter().any(|(a, _, _)| *a == addr)
                        && !(tight
                            && (t == addr
                                || joins.contains(&addr)
                                || t != rip && insts.iter().any(|(a, _, _)| *a == t)))
                    {
                        fell += 1;
                        backs += usize::from(t == rip);
                        if t != rip {
                            fallen.push(insts.len() - 1);
                        }
                        if tight && t != rip && !joins.contains(&t) {
                            joins.push(t);
                        }
                        jcc_chain = false;
                        continue;
                    }
                    // the block goes on after a Jcc into a Jcc that reads the same flags from NZCV
                    // (x86-emulator.md 10.47)
                    jcc_chain = cfg.nzcv_into_jcc
                        && forks.is_empty()
                        && fell == 0
                        && !cfg.single_step
                        && i.op == Op::Jcc
                        && !insts.iter().any(|(a, _, _)| *a == addr);
                    if jcc_chain {
                        continue;
                    }
                    // (POPF: it may set the trap flag, which traps after the next instruction:
                    // that one starts a block of its own, whose entry sees the request)
                    if i.is_block_end() || i.op == Op::Popf || split {
                        break;
                    }
                }
                Err(_) => {
                    if insts.is_empty() {
                        return Err(());
                    }
                    break;
                }
            }
        }
        if !region_on {
            break;
        }
        // a path ended (Config::region_max)
        seg_end.push(addr);
        let s0 = seg_start[seg_start.len() - 1];
        if insts.len() == s0 {
            // (it could not start: its fork leaves through a slot)
            seg_start.pop();
            seg_end.pop();
            let s = seg_start.len();
            if let Some(f) = forks.iter_mut().find(|f| f.1 == Taken::Path(s)) {
                f.1 = Taken::Exit;
            }
        } else if forks.last().is_some_and(|&(k, _)| k + 1 == insts.len()) {
            // (right after a fork: that Jcc ends the path as it ends a block)
            if forks.pop().is_some_and(|f| f.1 == Taken::Path(usize::MAX)) {
                pending.pop_back();
            }
        }
        // the next path, while the region has room
        while let Some((k, t)) = pending.pop_front() {
            let f = forks
                .iter_mut()
                .find(|f| f.0 == k)
                .expect("a pending path's fork");
            if insts.len() + 1 >= region_cap || seg_start.len() >= REGION_PATHS_MAX {
                f.1 = Taken::Exit;
                continue;
            }
            f.1 = Taken::Path(seg_start.len());
            seg_start.push(insts.len());
            addr = t;
            jcc_chain = false;
            continue 'paths;
        }
        break;
    }
    let mut inl = pooled(pool, &mut jit.xscr.inl);
    inl.resize(insts.len(), Inl::Plain);
    for &(c, r) in &inl_sites {
        (inl[c], inl[r]) = (Inl::Call, Inl::Ret(insts[c].0 + insts[c].1.len as u64));
    }
    for &(c, r, target, slot) in &ic_inl_sites {
        (inl[c], inl[r]) = (
            Inl::CallInd(target, slot),
            Inl::RetInd(insts[c].0 + insts[c].1.len as u64),
        );
    }
    // (Config::fallsb: LOOPSTEADY takes a self-loop's body; a superblock that is one
    // is translated again as without the switch. A Config::ycache_loop head, which
    // steady_candidate leaves to the translation, is approximated by a VEX instruction in it.)
    if fell > 0
        && forks.is_empty()
        && steady_candidate(jit, &cfg, rip, &insts, &inl)
        && !(cfg.ycache_loop && insts.iter().any(|(_, i, _)| i.vex != 0))
    {
        if counted() {
            FALLSB_STEADY.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        unpool(pool, &mut jit.xscr.inl, inl);
        unpool(pool, &mut jit.xscr.insts, insts);
        unpool(pool, &mut jit.xscr.hashed, hash.1);
        unpool(pool, &mut jit.xscr.seg_start, seg_start);
        jit.dry_reads.truncate(dry0.0);
        jit.dry_bytes.truncate(dry0.1);
        jit.dry_limited = dry0.2;
        jit.ahead.truncate(ahead0);
        return translate_with(jit, rip, tags, units, false);
    }
    let n = insts.len();
    // (Config::fallsb_f2: by instruction, a Jcc it went on past whose taken side leaves; empty
    // when there is none)
    let mut fallsb_fork: Vec<bool> = Vec::new();
    if cfg.fallsb_f2 && !fallen.is_empty() {
        fallsb_fork.resize(n, false);
        for &k in &fallen {
            fallsb_fork[k] = true;
        }
    }
    // Config::max_block_insts_simd: the block (or a region's code before its first fork) went
    // on past max_block_insts
    let long = !jit.block_short
        && unit.is_none()
        && forks.first().map_or(n, |f| f.0 + 1) > cfg.max_block_insts;
    // Config::unit_cap: a direct CALL's target may seed a function unit where no discovery
    // knows the callee (jit/funcseed.rs); nothing here changes the code. Hot-entry units never
    // ask discovery (translate/unit.rs form).
    if cfg.unit_cap > 0 && !jit.unit_hot {
        super::funcseed::note_calls(
            insts
                .iter()
                .filter(|(_, i, _)| i.op == Op::Call)
                .map(|(_, i, _)| i.target),
        );
    }
    // a region: at least one fork (Config::region_max)
    let region = region_on && !forks.is_empty() || unit.is_some();
    let end = if region_on || unit.is_some() {
        seg_end[seg_end.len() - 1]
    } else {
        addr
    };
    // (a unit's are counted once it is translated: one given up becomes a block)
    if counted() && !inl_sites.is_empty() && unit.is_none() {
        count_inlined(&inl_sites, &insts, false);
        CALLINL_BIG_SITES.fetch_add(inl_big.len() as u64, std::sync::atomic::Ordering::Relaxed);
    }
    if counted() && !ic_inl_sites.is_empty() {
        IC_CALLINL_SITES.fetch_add(
            ic_inl_sites.len() as u64,
            std::sync::atomic::Ordering::Relaxed,
        );
    }
    // flag liveness, backwards from the block's successors (the last instruction goes on at
    // `end` when it is a threaded jump, an inlined CALL or an inlined callee's RET)
    let (last_addr, last, _) = insts[n - 1];
    let last_goes_on = insts[n - 1].2 || inl[n - 1] != Inl::Plain;
    if jit.ahead_exec {
        jit.ahead_stop = !last_goes_on
            && matches!(
                last.op,
                Op::Ret
                    | Op::Retf
                    | Op::Jmp
                    | Op::JmpInd
                    | Op::FarJmp
                    | Op::Int3
                    | Op::Int
                    | Op::Ud2
                    | Op::Hlt
            );
    }
    let next = last_addr + last.len as u64;
    // A block that loops to its own start: its head's live-in comes from this block's own
    // backward analysis (iterated to a fixpoint below), not from the bounded forward peek,
    // which gives up on long flag-free loop bodies (SSE) and keeps every flag live.
    let self_loop = !last_goes_on
        && last.target == rip
        && matches!(
            last.op,
            Op::Jcc | Op::Loop | Op::Loope | Op::Loopne | Op::Jrcxz
        );
    let flags_cross = cfg.bits32 || cfg.x64_flags_calls;
    let mut jcc_end_fall: Option<bool> = None;
    let mut jcc_end_taken: Option<bool> = None;
    let mut jcc_end_taken_mask: Option<u64> = None;
    let mut live_out = match last.op {
        _ if last_goes_on => jit.live_in(end, 2),
        _ if self_loop => {
            let fall = jit.live_in(next, 2);
            if last.op == Op::Jcc {
                jcc_end_fall = Some(fall != 0);
            }
            fall
        }
        Op::Jcc | Op::Loop | Op::Loope | Op::Loopne | Op::Jrcxz => {
            let taken = jit.live_in(last.target, 2);
            let fall = jit.live_in(next, 2);
            if last.op == Op::Jcc {
                jcc_end_fall = Some(fall != 0);
                jcc_end_taken = Some(taken != 0);
                jcc_end_taken_mask = Some(taken);
            }
            taken | fall
        }
        Op::Jmp => jit.live_in(last.target, 2),
        // Flags cross calls and returns: some i386 compare helpers
        // return their result in ZF/CF to a Jcc after the CALL, and in x64 code mORMot's
        // refcount helper (`lock dec dword [rcx]; setbe al; ret`) reads the CF its caller left.
        // So a RET or an indirect call keeps every flag live, and a direct call
        // keeps what its target reads. Config::x64_flags_calls off: x64 code takes them as dead
        // there (the Windows x64 ABI). `call $+5` (the address-of-self idiom, in either mode)
        // goes on at the code after it, which may read the flags.
        Op::Ret if flags_cross => fl::ARITH,
        Op::Call if flags_cross || last.target == next => jit.live_in(last.target, 2),
        Op::CallInd if flags_cross => fl::ARITH,
        // (VMMATE_X86_PROBE: a probe at the callee or the return address logs RFLAGS)
        Op::Call | Op::CallInd | Op::Ret if !super::probe::any() => 0,
        _ if last.is_block_end() => fl::ARITH,
        _ => jit.live_in(next, 2),
    };
    // Stats::flags_call_blocks: an x64 block end whose flags stay live only because
    // Config::x64_flags_calls keeps them across the call or return
    let flags_calls = !cfg.bits32
        && cfg.x64_flags_calls
        && !last_goes_on
        && matches!(last.op, Op::Call | Op::CallInd | Op::Ret)
        && !(last.op == Op::Call && last.target == next)
        && live_out != 0;
    // a call the block goes on after (call_cont) reads what its target reads (a callee may
    // leave the caller's flags for the code after it) and the flags after it are the callee's;
    // under the x64 ABI rule (Config::x64_flags_calls off) x64 calls keep no flag, as at a
    // block's end, except `call $+5`. Under call_next `call $+5` is a push, which neither reads
    // nor writes flags.
    for (_, d) in &mut direct {
        d.reads_in = direct_call_reads_in(jit, &cfg, d);
    }
    let flags_rw = |jit: &mut Jit, at: u64, i: &Inst| -> (u64, u64) {
        // (VMMATE_X86_PROBE: the probe in front of the instruction logs RFLAGS, so every flag
        // is stored before it)
        if super::probe::at(at) {
            return (fl::ARITH, 0);
        }
        if let Some(&(_, d)) = direct.iter().find(|(a, _)| *a == at) {
            // a direct call inside the block reads what `direct_call_reads_in` says (guarded
            // indirect calls and `fault_flags` preserve all arithmetic flags; unguarded `call
            // rel32` reads what its target reads); the flags after it are the callee's
            return (d.reads_in, fl::ARITH);
        }
        // (Config::call_inline: an inlined CALL is its push; an inlined RET is its pop, and its
        // guard's miss leaves with the flags a RET at a block's end keeps)
        if !inl_sites.is_empty() {
            if inl_sites.iter().any(|&(c, _)| insts[c].0 == at) {
                return flag_rw_faults(i, &cfg);
            }
            if inl_sites.iter().any(|&(_, r)| insts[r].0 == at) {
                let (r, w) = flag_rw_faults(i, &cfg);
                return (r | if flags_cross { fl::ARITH } else { 0 }, w);
            }
        }
        // (Config::ic_callinl: a guarded CallInd's miss path calls an arbitrary callee, and its
        // inlined RET's guard miss leaves with the flags a RET keeps; neither writes flags.)
        if !ic_inl_sites.is_empty()
            && (ic_inl_sites.iter().any(|&(c, _, _, _)| insts[c].0 == at)
                || ic_inl_sites.iter().any(|&(_, r, _, _)| insts[r].0 == at))
        {
            let (r, w) = flag_rw_faults(i, &cfg);
            return (r | if flags_cross { fl::ARITH } else { 0 }, w);
        }
        let self_call = i.op == Op::Call && i.target == at + i.len as u64;
        if !cfg.call_cont || !matches!(i.op, Op::Call | Op::CallInd) || (cfg.call_next && self_call)
        {
            return flag_rw_faults(i, &cfg);
        }
        let r = match i.op {
            // (Config::fault_flags: the return address's push, an indirect target's load, may
            // fault, and the context shows every flag)
            _ if cfg.fault_flags => fl::ARITH,
            // (`call $+5` in x64 code: its "callee" is the code after it)
            _ if !flags_cross && !self_call => 0,
            Op::Call => jit.live_in(i.target, 2),
            _ => fl::ARITH,
        };
        (r, fl::ARITH)
    };
    let mut live_after = pooled(pool, &mut jit.xscr.live_after);
    live_after.resize(n, 0);
    // Config::nzcv_into_jcc: what the taken exit of each Jcc inside the block reads
    let mut exit_live = pooled(pool, &mut jit.xscr.exit_live);
    if cfg.nzcv_into_jcc {
        exit_live.extend((0..n).map(|k| match insts[k].1.op {
            Op::Jcc if k + 1 < n => jit.live_in(insts[k].1.target, 2),
            _ => 0,
        }));
    }
    let back_jcc = cfg.nzcv_into_jcc
        && insts[..n - 1]
            .iter()
            .any(|(_, i, _)| i.op == Op::Jcc && i.target == rip);
    loop {
        live_after[n - 1] = live_out;
        for k in (0..n - 1).rev() {
            let (r, w) = if cfg.nzcv_into_jcc && k + 2 < n && insts[k + 1].1.op == Op::Jcc {
                let (r, w) = flag_rw(&insts[k + 1].1);
                (r | exit_live[k + 1], w)
            } else {
                flags_rw(jit, insts[k + 1].0, &insts[k + 1].1)
            };
            live_after[k] = (live_after[k + 1] & !w) | r;
        }
        if !self_loop && !back_jcc {
            break;
        }
        // (a self-loop or an internal back edge under Config::fallsb_back, whose head is a call,
        // call_cont's blocks, or a Jcc of a chain, nzcv_into_jcc's: its taken exit reads what
        // exit_live says, and internal back edges also carry the block-local head liveness)
        let head = if native.is_some() && cfg.fault_flags {
            fl::ARITH
        } else {
            let (r0, w0) = flags_rw(jit, insts[0].0, &insts[0].1);
            (live_after[0] & !w0) | r0 | exit_live.first().copied().unwrap_or(0)
        };
        let mut grew = self_loop && live_out | head != live_out;
        if self_loop {
            live_out |= head;
        }
        if back_jcc {
            for k in 0..n - 1 {
                if insts[k].1.op == Op::Jcc
                    && insts[k].1.target == rip
                    && exit_live[k] | head != exit_live[k]
                {
                    exit_live[k] |= head;
                    grew = true;
                }
            }
        }
        if !grew {
            break;
        }
    }
    // A producer whose flags are consumed only by the next instruction through NZCV needs no
    // lazy-flags store.
    let mut elide = pooled(pool, &mut jit.xscr.elide);
    elide.extend((0..n).map(|k| {
        let Some(kind) = nzcv_kind(&insts[k].1, &cfg) else {
            return false;
        };
        if k + 1 >= n {
            return false;
        }
        // (not into a probed consumer: the probe's helper call clobbers NZCV and logs RFLAGS)
        if super::probe::at(insts[k + 1].0) {
            return false;
        }
        let c = &insts[k + 1].1;
        // (not into a consumer with a memory operand: when its access faults, the
        // exception context needs the producer's EFLAGS)
        if c.ops.iter().any(|o| matches!(o, Operand::Mem(_))) {
            return false;
        }
        // Config::cf_into_incdec: an INC/DEC replaces every lazy-flags register and takes
        // the CF it keeps from NZCV (`Tr::save_cf`), so CF, the only flag live here, needs
        // no store either (x86-emulator.md 10.47)
        // (not with VMMATE_X86_HELPER_OPS: a helper INC reads CF from RFLAGS)
        if cfg.cf_into_incdec && matches!(c.op, Op::Inc | Op::Dec) && helper_ops().is_empty() {
            return nz_map(kind, 1).is_some();
        }
        // NZCV-CARRIER: an ADC / SBB takes its carry-in from NZCV (`Tr::adc_sbb_nzcv`) and
        // writes every other flag
        // (not with VMMATE_X86_HELPER_OPS: a helper ADC reads CF from the record)
        if cfg.carrier_on()
            && matches!(c.op, Op::Adc | Op::Sbb)
            && !insts[k + 1].2
            && helper_ops().is_empty()
        {
            return nz_map(kind, 1).is_some();
        }
        // Config::nzcv_into_jcc: a chain of Jccs that all read NZCV, no exit of it reading
        // the flags
        if cfg.nzcv_into_jcc && c.op == Op::Jcc {
            let m = (k + 1..n)
                .take_while(|&j| insts[j].1.op == Op::Jcc)
                .last()
                .expect("k + 1 is a Jcc");
            // (the last one's taken side too: inside a superblock, Config::fallsb, the chain
            // may end before the block's last instruction, whose `exit_live` is 0)
            return (k + 1..=m)
                .all(|j| nz_map(kind, insts[j].1.cc >> 1).is_some() && exit_live[j] == 0)
                && live_after[m] == 0;
        }
        matches!(c.op, Op::Jcc | Op::Setcc | Op::Cmov)
            && live_after[k + 1] == 0
            && nz_map(kind, c.cc >> 1).is_some()
    }));
    // Config::fault_flags: a block ending in a Jcc whose taken path reads no flag (a loop's back
    // edge) after a register-only counter or compare: that producer sets NZCV for the Jcc
    // alone, and its flag record (INC/DEC's CF save with it) is written on the fall-through
    // exit only (Tr::exit_record), for the code after the loop, which may fault before it
    // writes a flag. Without this the record was paid in every iteration (X86-ABI-3 F3 cost
    // table: +25 to +83 % host instructions on the vector loop kernels).
    let exit_rec = n >= 2
        && cfg.fault_flags
        && !region
        && !cfg.single_step
        && !last_goes_on
        && last.op == Op::Jcc
        && !insts[n - 2].2
        && !super::probe::at(insts[n - 2].0)
        && !super::probe::at(last_addr)
        && !(cfg.x87_zone_links && insts.iter().any(|(_, i, _)| matches!(i.op, Op::X87(_))))
        && exit_record_form(&insts[n - 2].1)
        && nz_kind(&insts[n - 2].1).is_some_and(|k| nz_map(k, last.cc >> 1).is_some())
        && live_after[n - 1] != 0
        && {
            let taken = if self_loop {
                if native.is_some() && cfg.fault_flags {
                    fl::ARITH
                } else {
                    let (r0, w0) = flags_rw(jit, insts[0].0, &insts[0].1);
                    (live_after[0] & !w0) | r0 | exit_live.first().copied().unwrap_or(0)
                }
            } else {
                jcc_end_taken_mask.unwrap_or_else(|| jit.live_in(last.target, 2))
            };
            taken == 0
        };
    // Config::region_max: the paths (first and last instruction, the path of each instruction)
    // and each instruction's fork
    let nseg = if region { seg_start.len() } else { 0 };
    let seg_last: Vec<usize> = (0..nseg)
        .map(|s| seg_start.get(s + 1).copied().unwrap_or(n) - 1)
        .collect();
    let mut seg_of = vec![0usize; if region { n } else { 0 }];
    for s in 1..nseg {
        seg_of[seg_start[s]..=seg_last[s]].fill(s);
    }
    let mut fork_at: Vec<Option<Taken>> = vec![None; if region { n } else { 0 }];
    for &(k, t) in &forks {
        debug_assert!(t != Taken::Path(usize::MAX));
        fork_at[k] = Some(t);
    }
    if let Some(u) = &unit {
        fork_at.clone_from(&u.taken);
    }
    // (a Jcc inside a path is a fork, or chained by nzcv_into_jcc before the first fork)
    debug_assert!((0..fork_at.len()).all(|k| {
        fork_at[k].is_some()
            || insts[k].1.op != Op::Jcc
            || insts[k].2
            || seg_last.contains(&k)
            || forks.first().is_some_and(|f| k < f.0)
    }));
    // A region's flag liveness runs over its paths: an instruction's successors are the next
    // one of its path, its fork's taken edge (the head, a path's first instruction, or a side
    // exit's target), and a path's end reads what a block's end would (the head for a loop
    // edge), with the head iterated to a fixpoint. A producer's store goes when its consumer
    // reads it from NZCV and so does every Jcc that NZCV reaches after it, nothing else reading
    // the flags (`chain`).
    let (live_after, elide, unit_head_live) = if let Some(u) = &unit {
        u.liveness(jit, &cfg, &flags_rw)
    } else if !region {
        (live_after, elide, Vec::new())
    } else {
        // (a Jcc inside a path that is no fork, chained by Config::nzcv_into_jcc before the
        // first fork, leaves the same way when it does not go to the head)
        let exit_live: Vec<u64> = (0..n)
            .map(|k| match fork_at[k] {
                Some(Taken::Exit) => jit.live_in(insts[k].1.target, 2),
                None if insts[k].1.op == Op::Jcc
                    && insts[k].1.target != rip
                    && k != seg_last[seg_of[k]] =>
                {
                    jit.live_in(insts[k].1.target, 2)
                }
                _ => 0,
            })
            .collect();
        // what each path's end reads past the region, and whether it is a loop edge
        let seg_out: Vec<(u64, bool)> = (0..nseg)
            .map(|s| {
                let (a, l, thr) = insts[seg_last[s]];
                let next = a + l.len as u64;
                let to_head = !thr
                    && l.target == rip
                    && matches!(
                        l.op,
                        Op::Jcc | Op::Loop | Op::Loope | Op::Loopne | Op::Jrcxz | Op::Jmp
                    );
                match l.op {
                    _ if thr => (jit.live_in(seg_end[s], 2), false),
                    Op::Jmp if to_head => (0, true),
                    _ if to_head => (jit.live_in(next, 2), true),
                    Op::Jcc | Op::Loop | Op::Loope | Op::Loopne | Op::Jrcxz => {
                        (jit.live_in(l.target, 2) | jit.live_in(next, 2), false)
                    }
                    Op::Jmp => (jit.live_in(l.target, 2), false),
                    Op::Ret if flags_cross => (fl::ARITH, false),
                    Op::Call if flags_cross || l.target == next => {
                        (jit.live_in(l.target, 2), false)
                    }
                    Op::CallInd if flags_cross => (fl::ARITH, false),
                    Op::Call | Op::CallInd | Op::Ret if !super::probe::any() => (0, false),
                    _ if l.is_block_end() => (fl::ARITH, false),
                    _ => (jit.live_in(seg_end[s], 2), false),
                }
            })
            .collect();
        let mut live_after = vec![0u64; n];
        let mut live_before = vec![0u64; n];
        let mut head = if native.is_some() && cfg.fault_flags {
            fl::ARITH
        } else {
            0u64
        };
        loop {
            for k in (0..n).rev() {
                let s = seg_of[k];
                live_after[k] = if k == seg_last[s] {
                    let (o, h) = seg_out[s];
                    o | if h { head } else { 0 }
                } else {
                    live_before[k + 1]
                        | match fork_at[k] {
                            Some(Taken::Exit) => exit_live[k],
                            Some(Taken::Path(p) | Taken::Join(p)) => live_before[seg_start[p]],
                            None if insts[k].1.op == Op::Jcc && insts[k].1.target == rip => head,
                            None => exit_live[k],
                        }
                };
                let (r, w) = flags_rw(jit, insts[k].0, &insts[k].1);
                live_before[k] = (live_after[k] & !w) | r;
            }
            if live_before[0] | head == head {
                break;
            }
            head |= live_before[0];
        }
        // a Jcc that takes the producer's flags from NZCV (which it keeps for what follows)
        let nz_ok = |j: usize, kind: u64| {
            !insts[j].2
                && insts[j].1.op == Op::Jcc
                && !super::probe::at(insts[j].0)
                && nz_map(kind, insts[j].1.cc >> 1).is_some()
        };
        let chain = |j0: usize, kind: u64| -> bool {
            let mut work = vec![j0];
            let mut seen = vec![false; n];
            while let Some(j) = work.pop() {
                if std::mem::replace(&mut seen[j], true) {
                    continue;
                }
                if !nz_ok(j, kind) {
                    return false;
                }
                if j == seg_last[seg_of[j]] {
                    if live_after[j] != 0 {
                        return false;
                    }
                    continue;
                }
                let mut succ = [j + 1, usize::MAX];
                match fork_at[j] {
                    Some(Taken::Path(p)) => succ[1] = seg_start[p],
                    Some(Taken::Exit) if exit_live[j] != 0 => return false,
                    Some(_) => {}
                    // (every Jcc inside a path is a fork)
                    None => return false,
                }
                for f in succ.into_iter().filter(|&f| f != usize::MAX) {
                    if nz_ok(f, kind) {
                        work.push(f);
                    } else if live_before[f] != 0 {
                        return false;
                    }
                }
            }
            true
        };
        let elide: Vec<bool> = (0..n)
            .map(|k| {
                let Some(kind) = nzcv_kind(&insts[k].1, &cfg) else {
                    return false;
                };
                if k == seg_last[seg_of[k]] || super::probe::at(insts[k + 1].0) {
                    return false;
                }
                let c = &insts[k + 1].1;
                // (as above: a fault's context, INC/DEC's CF)
                if insts[k + 1].2 || c.ops.iter().any(|o| matches!(o, Operand::Mem(_))) {
                    return false;
                }
                if cfg.cf_into_incdec
                    && matches!(c.op, Op::Inc | Op::Dec)
                    && helper_ops().is_empty()
                {
                    return nz_map(kind, 1).is_some();
                }
                if cfg.carrier_on() && matches!(c.op, Op::Adc | Op::Sbb) && helper_ops().is_empty()
                {
                    return nz_map(kind, 1).is_some();
                }
                if c.op == Op::Jcc {
                    return chain(k + 1, kind);
                }
                matches!(c.op, Op::Setcc | Op::Cmov)
                    && live_after[k + 1] == 0
                    && nz_map(kind, c.cc >> 1).is_some()
            })
            .collect();
        (live_after, elide, Vec::new())
    };
    // (the flags the block reads before it writes them, a fault counting as a read of every flag
    // under Config::fault_flags: NZCV-CARRIER saves the carrier when nonzero, and dead-entry cold
    // exits write FOP = MATERIALIZED; a bound native entry runs before the x86 body and
    // may fault with entry flags)
    let entry_flags_live = (native.is_some() && cfg.fault_flags) || {
        let (r0, w0) = flags_rw(jit, insts[0].0, &insts[0].1);
        (live_after[0] & !w0) | r0 != 0
    };
    let unit_dead: Vec<bool> = if let Some(u) = &unit {
        u.seg_start
            .iter()
            .map(|&k| {
                let (r, w) = flags_rw(jit, insts[k].0, &insts[k].1);
                (live_after[k] & !w) | r == 0
            })
            .collect()
    } else {
        Vec::new()
    };
    let entry_live = cfg.carrier_on() && entry_flags_live;
    let head_lazy_back =
        cfg.carrier_on() && cfg.carrier_edge_trim && head_allows_lazy_back(&insts, &elide);
    let stubs = jit.stubs;
    // Deferred NaN checks (x86-emulator.md 10.38): runs of float operations checked once.
    // Should a run's translation not hold (defer::Live's checks), the block is translated
    // again without them.
    let defer_ok =
        cfg.exact_nan && cfg.nan_defer && !cfg.interp_only && !cfg.single_step && native.is_none();
    let mut cls = pooled(pool, &mut jit.xscr.cls);
    let plan = if !defer_ok {
        Vec::new()
    } else if region {
        // (per path: a run never goes from one path into the next)
        (0..nseg)
            .flat_map(|s| {
                let a = seg_start[s];
                defer::plan(&insts[a..=seg_last[s]], &mut cls)
                    .into_iter()
                    .map(move |mut r| {
                        r.k0 += a;
                        r.k1 += a;
                        r
                    })
            })
            .collect()
    } else {
        defer::plan(&insts, &mut cls)
    };
    let mut plan = Some(plan);
    let screen_ok = cfg.x87_screen_run
        && cfg.x87_carry
        && !cfg.x87_fz_fast
        && !cfg.interp_only
        && !cfg.single_step
        && native.is_none();
    let mut x87_plan = screen_ok.then(|| x87run::plan(&insts));
    // Config::region_max: each instruction's place in its region (the main loop's Tr::rg)
    let rg_at: Vec<Option<RgInst>> = (0..n)
        .map(|k| {
            region.then(|| {
                let s = seg_of[k];
                RgInst {
                    last: k == seg_last[s],
                    fork: fork_at[k],
                    goes_on: unit.as_ref().is_some_and(|u| {
                        matches!(insts[k].1.op, Op::Jmp | Op::Call | Op::CallInd)
                            && k == seg_last[s]
                            && matches!(u.fall[s], unit::Edge::Carry | unit::Edge::Join(_))
                    }),
                }
            })
        })
        .collect();
    // Config::x87_neon_jcc: the Jccs an x87 run may hold, side exits of a block that goes on after
    // them: taken, they leave through their slot (Config::nzcv_into_jcc, whose per-op code
    // closes the x87 zone before them; a region's side exit or a Jcc chained before its first
    // fork); never a back edge, a region's path or a unit's head, never under a probe
    let neon_jcc: Vec<bool> = (0..n)
        .map(|k| {
            let (a, i, thr) = &insts[k];
            i.op == Op::Jcc
                && !thr
                && cfg.x87_neon_jcc
                && cfg.nzcv_into_jcc
                && !cfg.single_step
                && i.target != rip
                && k + 1 < n
                && !super::probe::at(*a)
                && rg_at[k].is_none_or(|r| !r.last && matches!(r.fork, None | Some(Taken::Exit)))
        })
        .collect();
    // Config::x87_f64: runs of x87 arithmetic in doubles under 24/53-bit precision, checked
    // once (translate/x87f64.rs); screened runs cut at their bounds
    let mut f64_plan = if cfg.x87_f64
        && !cfg.x87_fz_fast
        && !cfg.interp_only
        && !cfg.single_step
        && native.is_none()
    {
        x87f64::plan(
            &insts,
            cfg.x87_static,
            cfg.x87_static_arith,
            cfg.x87_static && cfg.x87_short,
            cfg.x87_g1.then_some(&live_after[..]),
            cfg.x87_neon.then_some(&neon_jcc[..]),
            cfg.x87_neon && cfg.x87_neon_fcomi,
        )
    } else {
        Vec::new()
    };
    if !f64_plan.is_empty() {
        x87_plan = x87_plan.map(|p| x87f64::clip(p, &f64_plan, &insts));
        // Config::x87_range: none inside a double run, whose per-op code is then only its
        // fallback (a screened run there read FPSR again after the double run's own reads);
        // Config::x87_static: none either, its forward deoptimizations enter that per-op code
        // at its instructions
        if cfg.x87_range || cfg.x87_static {
            x87_plan = x87_plan.map(|p| {
                p.into_iter()
                    .filter(|&(a, b)| !f64_plan.iter().any(|&(c, d)| c <= a && b <= d))
                    .collect()
            });
        }
    }
    // Config::ycache_loop: a block looping to its own entry is translated once to learn which
    // upper halves an iteration reads before it writes them and where the back edge holds
    // them, then again with a loop head assuming those copies (the back edge moves or loads
    // each into its register)
    // (a region has several back edges: no loop head with copies)
    if region {
        cfg.ycache_loop = false;
    }
    // where control may enter other than from the instruction before (Tr::xjoin): the XMM
    // copies (Config::shuf_single) and an address in AD (Tr::ad_carry) are forgotten there
    let xjoin: Vec<u64> = if cfg.shuf_single || cfg.addr32_carry || cfg.lazy_fault_flags {
        let held = |t: u64| insts.iter().any(|x| x.0 == t);
        let mut v: Vec<u64> = insts
            .iter()
            .flat_map(|(a, i, _)| {
                let cont = matches!(i.op, Op::Call | Op::CallInd).then_some(a + i.len as u64);
                [(i.target != 0).then_some(i.target), cont]
            })
            .flatten()
            .filter(|&t| held(t))
            .collect();
        v.extend(
            seg_start
                .iter()
                .skip(1)
                .filter_map(|&s| insts.get(s).map(|x| x.0)),
        );
        v.push(rip);
        v.sort_unstable();
        v.dedup();
        v
    } else {
        Vec::new()
    };
    let self_loop_yc = cfg.ycache_loop
        && native.is_none()
        && !cfg.single_step
        && !cfg.trace_blocks
        && !last_goes_on
        && matches!(last.op, Op::Jcc | Op::Jmp)
        && last.target == rip;
    let mut mmx_warm_ok = cfg.mmx_warm
        && native.is_none()
        && !spin
        && cfg.block_spin == 0
        && !cfg.single_step
        && !cfg.trace_blocks
        && !region
        && !last_goes_on
        && matches!(last.op, Op::Jcc | Op::Jmp)
        && last.target == rip
        && !jit.t2_head(rip)
        && mmx::warm_loop_ok(&insts, cfg.avxq & AVXQ_FORMS != 0);
    let (mut yc_head, mut yc_read, mut yc_passes) = (None::<avx::YCache>, 0u16, 0);
    // Config::mmx_loop: the MMX copies a warm loop head assumes, learned like yc_head's
    let (mut mm_head, mut mm_passes) = (None::<avx::YCache>, 0);
    // (and the MMX copies a steady copy's head assumes, learned the same way, the passes shared)
    let mut steady_mm_head = None::<avx::YCache>;
    // Config::loop_steady: a self-loop block whose entry reads a flag gets a steady copy of
    // its body when its back edge leaves a record pending (Tr::steady_edge)
    let steady_ok = cfg.loop_steady
        && cfg.flags2_on()
        && cfg.fault_flags
        && steady_candidate(jit, &cfg, rip, &insts, &inl)
        && !region
        && unit.is_none()
        && native.is_none()
        && !exit_rec
        && !spin
        && !checked
        && !cfg.trace_blocks
        && !cfg.count_insns
        && !cfg.interp_only
        && !cfg.statemap_shadow
        && cfg.block_spin == 0
        && !super::probe::any()
        && jit.live_in(rip, 2) != 0;
    // (the copy broke the construction rule or ended in another state: without it)
    let mut steady_off = false;
    // (Config::statemap: the translation's records broke the construction rule, statemap.rs
    // `check`: translated again without records)
    let mut sm_off = false;
    // (... or a branch went past a state point: those instructions canonical at their start)
    let mut sm_eager: Vec<u64> = Vec::new();
    // (YCache::victim() exhaustion fallback: those instructions run through the helper)
    let mut pool_helper: Vec<u64> = Vec::new();
    loop {
        // (discard any helper instructions pushed by a retried emit pass)
        jit.harena.truncate(harena0);
        // (the Jit's buffer: no allocation per block; returned after placement)
        let relocs = std::mem::take(&mut jit.reloc_buf);
        let code = if cfg.xlate_pool {
            std::mem::take(&mut jit.code_buf)
        } else {
            Vec::new()
        };
        let runs = plan.take().unwrap_or_default();
        let (slots, conts, faults, ymarks) = (
            pooled(pool, &mut jit.xscr.slots),
            pooled(pool, &mut jit.xscr.conts),
            pooled(pool, &mut jit.xscr.faults),
            pooled(pool, &mut jit.xscr.ymarks),
        );
        let (grelocs, hrelocs, out_slots) = (
            pooled(pool, &mut jit.xscr.grelocs),
            pooled(pool, &mut jit.xscr.hrelocs),
            pooled(pool, &mut jit.xscr.out_slots),
        );
        // (Config::ywb needs the records: not without STATEMAP, nor after a broken rule)
        cfg.ywb = cfg.ywb && cfg.statemap && !sm_off && !cfg.single_step;
        // (Config::tier2_func: a CALL's target, a known function entry or a counted head;
        // tier2/func.rs)
        let t2_count = !cfg.single_step
            && !spin
            && native.is_none()
            && !cfg.interp_only
            && jit.t2f_counts(rip, unit.is_some());
        let mut t = Tr {
            jit,
            a: Asm::with_code(code),
            relocs,
            hrelocs,
            grelocs,
            nopic: cfg.bits32,
            riprel: false,
            start: rip,
            cfg,
            stubs,
            known: None,
            nzcv: None,
            nz_cur: None,
            elide: false,
            fuse_jcc_cc: None,
            fused_br: None,
            imul_next_of: false,
            imul_next_dst: 0,
            f2: None,
            f2_faults: Vec::new(),
            f2_nz: None,
            fop_stale: false,
            jcc_end_fall,
            jcc_end_taken,
            exit_rec: None,
            slots,
            out_slots,
            out_conts: Vec::new(),
            faults,
            nan_slow: Vec::new(),
            x87_tail: Vec::new(),
            x87z: false,
            x87_spans: Vec::new(),
            div_tail: Vec::new(),
            x87_done: usize::MAX,
            x87_carried: Vec::new(),
            x87_top_stale: false,
            x87_c1_dead: false,
            x87_vc: 0,
            x87_off: 0,
            x87_vc_on: false,
            nan_slow2: Vec::new(),
            ind_miss: Vec::new(),
            inl: Inl::Plain,
            inl_miss: Vec::new(),
            ic_inl_miss: Vec::new(),
            safe_point: None,
            t2f_ask: None,
            nhelpers: 0,
            bounds: Vec::with_capacity(n),
            deps: Vec::new(),
            x64_heap_hashed: Vec::new(),
            site_done: None,
            direct: direct.clone(),
            last_addr,
            crt_t1: false,
            mem_hint: None,
            ad_next: None,
            ad_carry: None,
            ad_src: false,
            mmx_run: false,
            prev_fence: !cfg.rdtsc_plain,
            fence_adj: false,
            prev_rdtsc: false,
            mmx_se: 0,
            hi_zero: 0,
            yc: avx::YCache::new(cfg.vra),
            mbk: None,
            next_maddubs: None,
            #[cfg(debug_assertions)]
            vra_guard_start: None,
            xeq: [XEQ_NONE; 16],
            gpr_alias: [(GALIAS_NONE, 0); 16],
            xjoin: xjoin.clone(),
            ydefer: false,
            mm_defer: false,
            mmx_warm_ok,
            warm_head: None,
            mm_head,
            mm_ok: false,
            warm_mm: None,
            mm_back: None,
            ymain: false,
            yc_head: None,
            yc_back: None,
            yc_read: 0,
            yc_written: 0,
            ymarks,
            ywb_failed: false,
            mmxr_failed: false,
            mmxr_start: false,
            pool_reloads: Vec::new(),
            mmxr_body: None,
            ystart: false,
            ystart_rec: (0, [0; 16]),
            pool_exhausted: None,
            pool_helper: pool_helper.clone(),
            zone_in: None,
            zone_x: Vec::new(),
            bcond_slots: Vec::new(),
            zone_self: Vec::new(),
            carrier: cfg.carrier_on(),
            carried: false,
            cform: None,
            cform_broken: false,
            cform_entry: None,
            slots_c: Vec::new(),
            nz_back: None,
            entry_flags_live,
            entry_live,
            flags_dead_in: false,
            head_lazy_back,
            nzcv_live_from: None,
            #[cfg(debug_assertions)]
            nzcv_trim_windows: Vec::new(),
            exit_known: None,
            edge_held: None,
            lane_a: None,
            conts,
            ics: Vec::new(),
            out_ics: Vec::new(),
            out_ic_skips: Vec::new(),
            lits32: Vec::new(),
            loops: false,
            loop_head: None,
            steady: false,
            steady_in: None,
            steady_head: None,
            steady_failed: false,
            steady_mm: steady_mm_head,
            steady_back: None,
            fallsb_fork: false,
            stale: Vec::new(),
            runs,
            next_run: 0,
            defer: None,
            deferred: Vec::new(),
            defer_failed: false,
            x87_runs: x87_plan.clone().unwrap_or_default(),
            x87_next_run: 0,
            x87_scr: None,
            x87_scr_done: Vec::new(),
            x87_scr_slow: Vec::new(),
            x87_scr_failed: false,
            x87_f64_runs: f64_plan.clone(),
            x87_f64_next: 0,
            x87_f64_join: None,
            x87_f64_done: Vec::new(),
            x87_static_failed: false,
            x87_g1_failed: false,
            x87_xit: None,
            x87_xits: Vec::new(),
            x87_ez: false,
            x87_neon_failed: false,
            rg: None,
            rg_bc: None,
            sm: cfg.statemap && !sm_off && !cfg.single_step,
            sm_eager: sm_eager.clone(),
            states: Vec::new(),
            other_records: false,
            fin: 0,
            insn_bound: 0,
            un: unit
                .as_ref()
                .map(|u| unit::Emit::new(u, unit_head_live.clone())),
        };
        t.a.soft_reach = Some(if unit.is_some() || long {
            unit::fixup_reach()
        } else {
            1 << 18
        });
        // (Config::loop_steady: not with a loop head holding YMM copies, nor with deferred runs,
        // whose plans follow the instructions once)
        t.steady = steady_ok && !steady_off && yc_head.is_none() && t.runs.is_empty() && t.sm;
        if tags {
            t.a.record_tags();
        }
        t.a.tag_class(cause::ENTRY, class::NONE);
        // Safe point: a thread asked to suspend leaves at the next block entry (consistent guest
        // state at an instruction boundary, see CpuState::pending).
        {
            t.a.ldr_uoff(1, X16, ST, crate::state::off::PENDING);
            let p = t.a.cbz_fwd(false, true, X16);
            t.safe_point = Some((p, rip));
        }
        // (Config::tier2_func: a function head's counter, past the safe point, which forward
        // links skip into, and before anything else; tier2/func.rs)
        if t2_count && t.a.pos() == super::tier2::func::AT {
            t.hrelocs.push((t.a.pos() as u32, HostRel::T2Count(rip)));
            t.t2f_ask = Some(super::tier2::func::emit(&mut t.a));
        }
        // NZCV-CARRIER (contract inv. 1): the flags arrive in the carrier; its record form right
        // after the safe point (a forward link enters past that pair), before anything that
        // clobbers NZCV, calls out or faults. A block whose flags are dead at its entry skips it.
        // (CARRIER_REC: a block whose entry flags only a fault reads keeps the carrier form
        // instead, carried.rs)
        if entry_live
            && !(!spin
                && cfg.block_spin == 0
                && !checked
                && !cfg.trace_blocks
                && yc_head.is_none()
                && native.is_none()
                && !region
                && unit.is_none()
                && t.carried_entry(&insts))
        {
            t.carrier_save();
        }
        if spin {
            // SPIN-THREADS: every iteration enters here (the back edge branches to the entry)
            t.call_helper(super::HostSlot::SpinWait, rip);
            if counted() {
                super::spinwait::SPIN_LOOPS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
        }
        if cfg.block_spin != 0 {
            // (Config::block_spin) a register-only delay: x16 is free after the safe point
            t.a.mov_imm(true, X16, cfg.block_spin as u64);
            let top = t.a.pos();
            t.a.sub_imm(true, X16, X16, 1);
            let back = t.a.cbz_fwd(true, true, X16);
            t.a.fix_bcond(back, top);
        }
        let mut dead_check_end = 0u32;
        if checked {
            // (a fault in the check, the code unmapped: the block's first instruction's)
            t.bounds.push((t.a.pos() as u32, rip));
            t.byte_check(&check);
            if !entry_flags_live && t.may_tear() {
                dead_check_end = t.a.pos() as u32;
            }
        }
        if entry_live && (spin || checked || cfg.trace_blocks) {
            // (their compares and helper calls clobbered NZCV: the entry's record stands)
            t.nzcv = None;
        }
        if let Some(h) = yc_head {
            // the loop head: the copies loaded, the suspend check again (every iteration
            // passes one, as when the back edge branched to the entry)
            t.ycache_preamble(h);
            let head = t.a.pos();
            t.a.ldr_uoff(1, X16, ST, crate::state::off::PENDING);
            let p = t.a.cbz_fwd(false, true, X16);
            t.yc_head = Some((h, head, p));
            if t.head_lazy_back {
                t.clear_lazy_head_flags();
            } else {
                t.nzcv_live_from = None;
            }
        }
        if cfg.trace_blocks && std::env::var_os("VMMATE_X86_TRACE_DECODE").is_some() {
            for (a, i, th) in insts.iter() {
                eprintln!(
                    "vmmate-x86: decode {a:#x} len {} {:?} size {} target {:#x}{} {:?}",
                    i.len,
                    i.op,
                    i.size,
                    i.target,
                    if *th { " (threaded)" } else { "" },
                    i.ops
                );
            }
        }
        if cfg.trace_blocks {
            t.call_helper(super::HostSlot::TraceBlock, rip);
        }
        if cfg.count_insns {
            t.a.mov_imm(true, X16, &super::coverage::EXECUTED as *const _ as u64);
            t.a.mov_imm(true, X17, n as u64);
            t.a.ldopal(8, 0, X17, ZR, X16);
        }
        t.a.tag_class(cause::BODY, class::NONE);
        let mut body = None;
        if let Some(nb) = &native {
            t.bounds.push((t.a.pos() as u32, rip));
            t.native_entry(nb, rip);
            body = Some(t.a.pos() as u32);
        }
        let mutate = super::MUTATE.load(std::sync::atomic::Ordering::Relaxed);
        // the instruction `mutate` names (by its number among the translated ones)
        let (mut chosen, mut nth) = (None, (mutate >> 40) as u8);
        // Config::region_max: per path, the B.cond of its fork and the translation state after it
        let mut path_in: Vec<Option<(usize, PathState)>> = vec![None; nseg];
        let mut far = false;
        let mut splits_seen = false;
        // (Config::loop_steady: the body twice, the second time as the steady copy when the
        // first one's back edge went there)
        let reps = if t.steady { 2 } else { 1 };
        for (j, (a, i, threaded)) in insts.iter().cycle().take(reps * n).enumerate() {
            let k = j % n;
            if j == n && !t.steady_begin() {
                break;
            }
            t.cform_entry_end(k);
            if unit.is_some() && t.a.pos() > unit::host_max() {
                far = true;
                break;
            }
            // (Config::max_block_insts_simd: the code so far and a stub for each link slot)
            if long
                && t.a.pos() + (t.slots.len() + t.conts.len()) * LINK_STUB_BYTES > block_host_max()
            {
                far = true;
                break;
            }
            t.inl = inl[k];
            t.fallsb_fork = fallsb_fork.get(k).copied().unwrap_or(false);
            if region {
                let s = seg_of[k];
                if let Some(u) = &unit {
                    // (Config::unit_cap: the previous segment's edge, then this one's head)
                    if s > 0 && k == seg_start[s] {
                        t.unit_seg(u, s, unit_dead[s], &mut path_in);
                        t.nzcv_live_from = None;
                    }
                } else if s > 0 && k == seg_start[s] {
                    // the previous path's end (a link to where it stopped, unless its last
                    // instruction left already; AVXQ_DEFER: its last instruction may have left
                    // upper halves unstored, which the fork's state below would drop), then this
                    // path, from its fork's state
                    let (_, l, thr) = insts[k - 1];
                    if !l.is_block_end() || thr {
                        t.yflush();
                        t.slot(seg_end[s - 1]);
                    }
                    let (bc, st) = path_in[s]
                        .take()
                        .expect("a path's fork is translated first");
                    let here = t.a.pos();
                    t.a.fix_bcond(bc, here);
                    t.set_path_state(st);
                    t.nzcv_live_from = None;
                    t.gpr_alias_clear();
                }
                t.rg = rg_at[k];
            }
            if cfg.maddubs_keep_wide {
                t.mb_enter(*a);
            }
            // (Config::flags2: the pending record written before an instruction that does not
            // keep it)
            if !*threaded
                && !t.f2_keeps(*a, k, i)
                && !t.carried_keep(k, &insts)
                && !t.mmx_keeps_pend(i)
            {
                t.f2_canon();
            }
            let ci = if tags { class_of(i) } else { class::NONE };
            // (AVXQ_DEFER: unstored upper halves go to the state before anything a run or this
            // instruction may emit that can fault, call out or leave)
            if cfg.ywb {
                if cfg.vra && avx::clobbers_low_pool(i, &cfg) {
                    if t.yc.has_dirty() && !avx::ywb_keeps(i, cfg.ycache_loop) {
                        t.yflush();
                    }
                } else {
                    t.ywb_begin(i);
                }
            } else if t.yc.has_dirty() && !avx::keeps_dirty(i, &cfg) {
                t.yflush();
            }
            if t.yc.has_mm_dirty() && !t.mm_keeps(i) {
                t.mflush();
            }
            if cfg.maddubs_keep_wide {
                t.mb_sync_end();
            }
            t.a.tag_class(cause::NAN_RUN, ci);
            t.run_begin(k);
            t.a.tag_class(cause::BODY, ci);
            t.nz_cur = t.nzcv.take();
            if *threaded {
                t.nzcv = t.nz_cur;
                t.run_note(k, (*a, *i, true, 0, false), 0);
                continue;
            }
            // x87 zones under the default FPCR (Tr::x87_zone): opened by an x87 instruction,
            // closed before SSE/AVX float work and before the block's last instruction
            // (Config::x87_neon_zone: not by a zone-free run's first, whose per-op code opens it)
            let x87 = if t.x87z {
                !crate::interp::touches_mxcsr(i.op)
                    && !(k + 1 == insts.len() && i.is_block_end() && !t.zone_exits(i))
                    && !(cfg.call_cont && matches!(i.op, Op::Call | Op::CallInd))
                    && !(cfg.nzcv_into_jcc && i.op == Op::Jcc && k + 1 < insts.len())
                    // (Config::call_inline: so the guard's miss never leaves with the zone's FPCR)
                    && t.inl == Inl::Plain
            } else {
                matches!(i.op, Op::X87(_))
                    && !cfg.interp_only
                    && !t.x87_f64_zone_free(k, &insts)
                    && !t.x87_fpcr_free(k, i)
            };
            if x87 != t.x87z {
                // (the code past the switch, entered by a block still in a zone: the first
                // code after the safe-point check only; never past a ycache_loop preamble,
                // which an express entry would skip)
                let first = x87
                    && t.a.pos() == if t.entry_live { 16 } else { 8 }
                    && t.zone_links()
                    && t.yc_head.is_none();
                t.x87_zone(x87);
                t.x87z = x87;
                if first {
                    t.zone_in = Some(t.a.pos());
                    t.nzcv_live_from = None;
                }
            }
            // (pending x87 tails before they fall out of their branches' reach; not inside a
            // deferred run, which emits them before it begins)
            if t.defer.is_none() && t.x87_scr.is_none() {
                let k = t.a.tag_class(cause::X87_TAIL, class::X87);
                t.x87_tails_if_far();
                t.a.untag(k);
            }
            t.a.tag_class(cause::BODY, ci);
            let h0 = t.nhelpers;
            t.x87_c1_dead = cfg.x87_pe_sticky
                && insts.get(k + 1).is_some_and(|(_, n, threaded)| {
                    !threaded && matches!(n.op, Op::X87(c) if x87::writes_c1(c))
                });
            // (Config::x87_splits: an x87 group starts here)
            if cfg.x87_splits
                && matches!(i.op, Op::X87(_))
                && t.defer.is_none()
                && !insts[..k]
                    .iter()
                    .rev()
                    .find(|e| !e.2)
                    .is_some_and(|e| matches!(e.1.op, Op::X87(_)))
            {
                let entries = if splits_seen {
                    None
                } else {
                    splits_seen = true;
                    x87splits::record(rip, cfg.bits32, &insts)
                };
                t.x87_splits_bump(entries);
            }
            t.a.tag(cause::X87_RUN);
            let f0 = (t.x87_g1_failed, t.x87_static_failed);
            t.x87_f64_begin(
                k,
                &insts,
                x87f64::G1Ctx {
                    insts: &insts,
                    live: &live_after,
                    elide: &elide,
                    inl: &inl,
                    rg: &rg_at,
                },
            );
            t.x87_run_begin(k);
            t.x87_f64_label(k, matches!(i.op, Op::X87(_)));
            t.x87_neon_blame(f0);
            t.a.tag(cause::BODY);
            let (mut live, mut el) = (live_after[k], elide[k]);
            // (an INC/DEC's CF comes from the record before it, which must be in place)
            if exit_rec
                && k + 2 == insts.len()
                && (t.known.is_some() || !matches!(i.op, Op::Inc | Op::Dec) || live & fl::CF == 0)
            {
                t.exit_rec = Some((*i, t.known, live));
                (live, el) = (cc_mask(insts[k + 1].1.cc), true);
            }
            let fuse_ok = el
                || (cfg.lazy_fault_flags
                    && t.f2_on()
                    && ((cfg.jcc_sink && k + 2 == insts.len())
                        || (k + 2 < insts.len()
                            && fallsb_fork.get(k + 1).copied().unwrap_or(false))));
            t.fuse_jcc_cc = (cfg.v8_codegen
                && !t.carrier
                && fuse_ok
                && matches!(i.op, Op::Test | Op::Cmp)
                && t.exit_rec.is_none()
                && t.rg.is_none()
                && !(cfg.x87_zone_links && t.x87z)
                && k + 1 < insts.len()
                && !insts[k + 1].2
                && (!cfg.lazy_fault_flags || !super::probe::at(insts[k + 1].0))
                && insts[k + 1].1.op == Op::Jcc
                && !t.steady_jcc(insts[k + 1].0, &insts[k + 1].1)
                && !insts
                    .get(k + 2)
                    .is_some_and(|(_, j, th)| !th && j.op == Op::Jcc))
            .then(|| insts[k + 1].1.cc);
            t.imul_next_of = false;
            t.imul_next_dst = 0;
            if cfg.v8_codegen
                && cfg.lazy_fault_flags
                && !t.carrier
                && i.op == Op::Imul
                && !t.rg.is_some_and(|r| r.last)
                && k + 1 < insts.len()
            {
                let (na, ref ni, nth) = insts[k + 1];
                if !nth
                    && !super::probe::at(na)
                    && !t.sm_eager.contains(&na)
                    && matches!(ni.op, Op::Jcc | Op::Setcc | Op::Cmov)
                    && (ni.cc >> 1) == 0
                {
                    if ni.op == Op::Jcc {
                        let is_end = k + 2 == insts.len();
                        let is_self_loop =
                            ni.target == rip && !cfg.single_step && !t.jit.t2_head(rip);
                        // Exclude cases where `Jcc` will `f2_canon()` / `state_canon()` before
                        // reading OF anyway: x87 zones, non-steady self-loops (under `xlate_jcc`,
                        // or with live loop-head flags), and both-live block-end `Jcc`s.
                        // Dirty YMM/MMX is NOT excluded: `ywb_begin`/`yflush`/`mflush` runs before
                        // `jcc_sink_jcc` without touching `f2` or NZCV, so `jcc_sink` still fires.
                        t.imul_next_of = !(cfg.x87_zone_links && t.x87z)
                            && if is_self_loop {
                                t.steady_jcc(na, ni)
                                    || (!cfg.xlate_jcc && t.jit.live_in(rip, 2) == 0)
                            } else if is_end {
                                (!cfg.xlate_jcc || (cfg.jcc_sink && t.rg.is_none()))
                                    && (!t.jcc_fall_live(na, na + ni.len as u64)
                                        || !t.jcc_taken_live(na, ni.target))
                            } else {
                                !cfg.xlate_jcc
                                    || (fallsb_fork.get(k + 1).copied().unwrap_or(false)
                                        && cfg.nzcv_into_jcc)
                            };
                    } else {
                        t.imul_next_of = true;
                        t.imul_next_dst = match ni.ops[0] {
                            Operand::Gpr { num, .. } | Operand::High8(num) => 1u16 << num,
                            _ => 0,
                        };
                    }
                }
            }
            t.ymain = true;
            t.next_maddubs = if cfg.vra
                && cfg.maddubs_keep
                && i.vex != 0
                && i.op == Op::Vx(Vx::Pmaddubsw)
                && let Operand::Xmm(b) = i.ops[1]
            {
                let mut found = None;
                for (na, ni, threaded) in &insts[k + 1..] {
                    if *threaded || t.xjoin.binary_search(na).is_ok() {
                        break;
                    }
                    if ni.vex != 0 && ni.op == Op::Vx(Vx::Pmaddubsw) {
                        if ni.ops[1] == Operand::Xmm(b) {
                            found = Some(b);
                        }
                        break;
                    }
                    if !cfg.maddubs_keep_wide
                        || !avx::mb_preserves(
                            ni,
                            b,
                            cfg.avxq,
                            cfg.vra,
                            cfg.native_forms,
                            cfg.avx2_fast,
                        )
                    {
                        break;
                    }
                }
                found
            } else {
                None
            };
            let (f0, pend) = (t.faults.len(), t.f2);
            let p0 = t.one(*a, i, live, el);
            t.next_maddubs = None;
            t.fuse_jcc_cc = None;
            t.imul_next_of = false;
            t.imul_next_dst = 0;
            t.ymain = false;
            if t.pool_exhausted.is_some() {
                break;
            }
            if t.known != Some((NZCV, 8)) {
                t.nzcv_live_from = None;
            }
            if let Some(pend) = pend {
                let n = t.faults.len();
                t.f2_faults.extend((f0..n).map(|j| (j, pend)));
            }
            if let Some(RgInst {
                fork: Some(Taken::Path(s)),
                ..
            }) = t.rg
            {
                let bc = t
                    .rg_bc
                    .take()
                    .expect("a fork into a path leaves its B.cond");
                path_in[s] = Some((bc, t.path_state()));
            }
            t.run_note(k, (*a, *i, false, live, el), p0 / 4);
            t.x87_run_note(k, (*a, *i, live, el, t.x87_c1_dead));
            let f0 = (t.x87_g1_failed, t.x87_static_failed);
            t.x87_f64_note(k);
            t.x87_neon_blame(f0);
            if t.nhelpers != h0 && t.defer.is_some() {
                t.defer_failed = true;
            }
            if mutate != 0 && chosen.is_none() {
                if nth == 0 {
                    chosen = Some((p0, t.a.pos()));
                }
                nth = nth.wrapping_sub(1);
            }
        }
        t.cform_entry_end(usize::MAX);
        if let Some(fail_addr) = t.pool_exhausted {
            #[cfg(feature = "test-hooks")]
            POOL_EXHAUST_FALLBACKS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if !pool_helper.contains(&fail_addr) {
                t.give_back();
                pool_helper.push(fail_addr);
                plan = Some(t.runs.clone());
                continue;
            }
            if cfg.vra {
                // Row 933 N1: retrying this single block with `vra = false` under a VRA-on Jit is
                // safe — statemap records carry explicit physical register numbers (`18..=31`),
                // helper stubs preserve a superset of `v18..v31` state, and this block's statemap
                // records describe its own `v24..v31` pool.
                t.give_back();
                cfg.vra = false;
                plan = Some(t.runs.clone());
                continue;
            }
            t.drop_translation(harena0, ahead0);
            return Err(());
        }
        if far && unit.is_some() {
            // a unit too large for its branches' reach (B.cond, CBNZ: 1 MiB) once the tails
            // `finish` places after it are added: the block or region instead
            t.unit_give_up(harena0, ahead0);
            return translate_with(jit, rip, tags, false, fallsb);
        }
        if far {
            // Config::max_block_insts_simd: a long block past its host-code bound
            t.long_give_up(harena0, ahead0);
            return translate_short(jit, rip, tags, units, fallsb);
        }
        t.a.tag_class(cause::BODY, class::NONE);
        if let Some(u) = &unit {
            t.unit_fall(u, nseg - 1);
            t.f2_canon();
            t.fop_clear_if_dirty();
            t.yflush();
        } else {
            t.f2_canon();
            t.fop_clear_if_dirty();
            t.yflush();
            if !last.is_block_end() || last_goes_on {
                if last.op == Op::Popf && !last_goes_on {
                    // a POPF that set TF kicks its own thread: the trap comes after the next
                    // instruction, whose block's entry check a forward link skips
                    // (`Jit::link_entry`): the request is seen here
                    t.a.ldr_uoff(1, X16, ST, crate::state::off::PENDING);
                    let p = t.a.cbz_fwd(false, false, X16);
                    t.guest_imm(X16, end);
                    t.a.movz(true, X17, 0, 0);
                    t.b_to(t.stubs.exit);
                    let here = t.a.pos();
                    t.a.fix_bcond(p, here);
                }
                t.slot(end);
            }
        }
        let zone_entry = t.zone_in.map(|zi| t.zone_stub(zi));
        t.finish();
        if let Some(fail_addr) = t.pool_exhausted {
            #[cfg(feature = "test-hooks")]
            POOL_EXHAUST_FALLBACKS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if !pool_helper.contains(&fail_addr) {
                t.give_back();
                pool_helper.push(fail_addr);
                plan = Some(t.runs.clone());
                continue;
            }
            if cfg.vra {
                // Row 933 N1: retrying this single block with `vra = false` under a VRA-on Jit is
                // safe — statemap records carry explicit physical register numbers (`18..=31`),
                // helper stubs preserve a superset of `v18..v31` state, and this block's statemap
                // records describe its own `v24..v31` pool.
                t.give_back();
                cfg.vra = false;
                plan = Some(t.runs.clone());
                continue;
            }
            t.drop_translation(harena0, ahead0);
            return Err(());
        }
        let unit_need = ((t.a.pos() + 15) & !15) + super::cache::LOOP_ALIGN;
        if unit.is_some()
            && (t.a.lost_reach
                || t.a.pos() >= unit::host_reach()
                || unit_need > t.jit.cache.remaining())
        {
            // its tails took it past the reach of a branch into them (B.cond, CBNZ, ADR: 1 MiB),
            // or it would not fit the remaining room of a small code cache (including alignment
            // padding up to LOOP_ALIGN and CodeCache::push's 16-byte rounding)
            t.unit_give_up(harena0, ahead0);
            return translate_with(jit, rip, tags, false, fallsb);
        }
        if long && (t.a.lost_reach || t.a.pos() > block_host_max()) {
            // Config::max_block_insts_simd: a long block whose code passed its bound once the
            // tails and link stubs were placed, or whose branch into them lost its reach
            t.long_give_up(harena0, ahead0);
            return translate_short(jit, rip, tags, units, fallsb);
        }
        if t.a.lost_reach || t.a.pos() >= unit::host_reach() {
            // its code passed a short branch's reach (TBZ 32 KiB; B.cond, CBZ, ADR 1 MiB): blocks
            // that diagnostic levers or inlining grew. Translated again with half its
            // instructions; a single instruction is left to the interpreter
            t.drop_translation(harena0, ahead0);
            if counted() {
                BLOCK_REACH_GIVEUP.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            // (each retry's cap half the last one's at most, whatever its instructions came to)
            let cap = match jit.block_reach {
                0 => n,
                c => c.min(n),
            } / 2;
            if cap == 0 {
                return Err(());
            }
            return translate_reach(jit, rip, tags, cap);
        }
        if t.mmxr_failed {
            // Config::mmxr's rule did not hold: the block with MMX values stored before every
            // instruction that can raise
            if counted() {
                mmx::MMXR_RETRIES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            assert!(cfg.mmxr, "an MMXR retry without MMXR");
            t.give_back();
            // (and plain: no warm head, no steady copy)
            cfg.mmxr = false;
            mmx_warm_ok = false;
            steady_off = true;
            plan = Some(t.runs.clone());
            continue;
        }
        if t.ywb_failed {
            // Config::ywb's construction rule did not hold: the block with upper halves
            // stored at every instruction that can raise
            if counted() {
                avx::YWB_RETRIES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            t.give_back();
            cfg.ywb = false;
            plan = Some(t.runs.clone());
            continue;
        }
        if t.x87_scr_failed {
            // a screened x87 run's translation did not hold: the block without them
            if counted() {
                x87run::X87_SCREEN_RETRIES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            t.give_back();
            x87_plan = Some(Vec::new());
            plan = Some(t.runs.clone());
            continue;
        }
        if (t.x87_g1_failed || t.x87_static_failed) && cfg.x87_neon && t.x87_neon_failed {
            // Config::x87_neon: a run holding a Jcc or FNSTSW did not hold: the block with G1's
            // runs alone
            if counted() {
                x87f64::X87_NEON_RETRIES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            t.give_back();
            cfg.x87_neon = false;
            f64_plan = x87f64::plan(
                &insts,
                cfg.x87_static,
                cfg.x87_static_arith,
                cfg.x87_static && cfg.x87_short,
                cfg.x87_g1.then_some(&live_after[..]),
                None,
                cfg.x87_neon && cfg.x87_neon_fcomi,
            );
            plan = Some(t.runs.clone());
            continue;
        }
        if t.x87_g1_failed {
            // Config::x87_g1: a run's integer code or translation state did not hold: the block
            // with runs of x87 instructions alone
            if counted() {
                x87f64::X87_G1_RETRIES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            t.give_back();
            cfg.x87_g1 = false;
            f64_plan = x87f64::plan(
                &insts,
                cfg.x87_static,
                cfg.x87_static_arith,
                cfg.x87_static && cfg.x87_short,
                None,
                None,
                cfg.x87_neon && cfg.x87_neon_fcomi,
            );
            plan = Some(t.runs.clone());
            continue;
        }
        if t.x87_static_failed {
            // Config::x87_static: a forward deoptimization's entry did not hold: the block
            // without double runs
            if counted() {
                x87f64::X87_STATIC_RETRIES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            t.give_back();
            f64_plan = Vec::new();
            plan = Some(t.runs.clone());
            continue;
        }
        if t.steady_failed {
            // Config::loop_steady: the copy ended in another state than it began in
            if counted() {
                LOOP_STEADY_DROPPED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            t.give_back();
            steady_off = true;
            plan = Some(t.runs.clone());
            continue;
        }
        if self_loop_yc
            && yc_passes < 3
            && let Some(back) = t.yc_back
        {
            // (the upper halves read before written: from the pass without a head; later
            // passes place them where the last back edge held them, until that is the head)
            if yc_head.is_none() {
                yc_read = t.yc_read;
            }
            let loop_low_ok = !cfg.vra
                || !insts
                    .iter()
                    .any(|(_, i, _)| avx::clobbers_low_pool(i, &cfg));
            let h = back.loop_head(yc_read, 1 + cfg.nan_acc2 as usize, loop_low_ok);
            if !h.is_empty() && yc_head != Some(h) {
                yc_head = Some(h);
                yc_passes += 1;
                t.give_back();
                plan = Some(t.runs.clone());
                continue;
            }
        }
        if cfg.mmx_loop
            && mm_passes < 3
            && let Some(back) = t.mm_back
        {
            // (Config::mmx_loop: the warm head assumes the MMX copies the last back edge held,
            // each in its register, until that is the head)
            let h = back.mm_loop_head();
            if !h.is_empty() && mm_head != Some(h) {
                mm_head = Some(h);
                mm_passes += 1;
                t.give_back();
                plan = Some(t.runs.clone());
                continue;
            }
        }
        if cfg.mmx_loop
            && mm_passes < 3
            && t.steady_head.is_some()
            && let Some(back) = t.steady_back
        {
            // (Config::loop_steady: the steady copy's head likewise assumes the MMX copies its
            // own back edge held)
            let h = back.mm_loop_head();
            if !h.is_empty() && steady_mm_head != Some(h) {
                steady_mm_head = Some(h);
                mm_passes += 1;
                t.give_back();
                plan = Some(t.runs.clone());
                continue;
            }
        }
        if t.defer_failed {
            // a run's translation did not hold: the block without deferred runs
            if counted() {
                DEFER_RETRIES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            t.give_back();
            plan = Some(Vec::new());
            continue;
        }
        if t.cform_broken {
            // (CARRIER_REC: NZCV written under the kept carrier form, carried.rs)
            STATEMAP_RETRIES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            t.give_back();
            plan = Some(t.runs.clone());
            sm_off = true;
            continue;
        }
        // (Config::x87_neon: every side exit's branch went to its stub before the block is
        // published)
        debug_assert!(
            t.x87_xits.is_empty() && t.x87_f64_done.iter().all(|d| d.exits_patched(&t.a.code))
        );
        if t.sm && !t.states.is_empty() {
            // Config::statemap: the construction rule (statemap.rs `check`) before the records
            // are published; a gap costs the records, never precision (debug builds stop)
            // (BLs to the FPCR stub return having clobbered x16, x17, x30 and NZCV only)
            let fpcr = t.stubs.fpcr;
            let mut fp = pooled(pool, &mut t.jit.xscr.fp);
            fp.extend(
                (t.relocs.iter())
                    .filter(|r| r.1 && r.2 == fpcr)
                    .map(|r| r.0),
            );
            let mut exits = pooled(pool, &mut t.jit.xscr.exits);
            exits.extend(
                (t.relocs.iter())
                    .filter(|r| !(r.1 && r.2 == fpcr))
                    .map(|r| r.0)
                    .chain(t.out_slots.iter().map(|s| s.0)),
            );
            let rule = super::statemap::check(
                &t.a.code,
                &t.bounds,
                &t.states,
                &exits,
                &fp,
                t.fin,
                cfg!(debug_assertions),
            );
            unpool(pool, &mut t.jit.xscr.fp, fp);
            unpool(pool, &mut t.jit.xscr.exits, exits);
            if let Err(e) = rule {
                if t.steady_head.is_some() {
                    // Config::loop_steady: the copy's records broke the rule: without it
                    LOOP_STEADY_RETRIES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    t.give_back();
                    steady_off = true;
                    plan = Some(t.runs.clone());
                    continue;
                }
                if let Some(a) = e.eager.filter(|a| !sm_eager.contains(a)) {
                    STATEMAP_EAGER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    if sm_eager.is_empty() {
                        STATEMAP_EAGER_BLOCKS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                    sm_eager.push(a);
                    #[cfg(feature = "test-hooks")]
                    {
                        let mut seen = super::EAGER_SEEN.lock().unwrap_or_else(|e| e.into_inner());
                        if seen.len() < 1 << 20 {
                            seen.push(a);
                        }
                    }
                    t.give_back();
                    plan = Some(t.runs.clone());
                    continue;
                }
                debug_assert!(
                    false,
                    "vmmate-x86: STATEMAP construction rule broken in the block at {rip:#x}: {e}"
                );
                STATEMAP_RETRIES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                t.give_back();
                plan = Some(t.runs.clone());
                sm_off = true;
                continue;
            }
        }
        if counted() && t.yc_head.is_some() {
            YCACHE_LOOP_HEADS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        if counted() && long {
            BLOCK_LONG.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        if counted() && t.steady_head.is_some() {
            LOOP_STEADY.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if t.steady_mm.is_some() {
                MMX_STEADY_HEADS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
        }
        if counted()
            && let Some(u) = &unit
        {
            u.count();
            if !inl_sites.is_empty() {
                count_inlined(&inl_sites, &insts, true);
                CALLINL_BIG_SITES
                    .fetch_add(inl_big.len() as u64, std::sync::atomic::Ordering::Relaxed);
            }
        }
        if counted() && fell > 0 {
            use std::sync::atomic::Ordering::Relaxed;
            FALLSB_BLOCKS.fetch_add(1, Relaxed);
            FALLSB_EXITS.fetch_add((fell - backs) as u64, Relaxed);
            FALLSB_BACK.fetch_add(backs as u64, Relaxed);
            FALLSB_INSTS.fetch_add(n as u64, Relaxed);
        }
        if counted() && region && unit.is_none() {
            use std::sync::atomic::Ordering::Relaxed;
            REGIONS.fetch_add(1, Relaxed);
            REGION_PATHS.fetch_add(nseg as u64 - 1, Relaxed);
            REGION_INSTS.fetch_add(n as u64, Relaxed);
            REGION_SIDE_EXITS.fetch_add(
                forks.iter().filter(|f| f.1 == Taken::Exit).count() as u64,
                Relaxed,
            );
        }
        if counted() {
            x87run::X87_SCREEN_RUNS.fetch_add(
                t.x87_scr_done.len() as u64,
                std::sync::atomic::Ordering::Relaxed,
            );
            x87f64::X87_F64_RUNS.fetch_add(
                t.x87_f64_done.len() as u64,
                std::sync::atomic::Ordering::Relaxed,
            );
            for d in &t.x87_f64_done {
                if d.ezone {
                    x87f64::X87_NEON_ZONE_RUNS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
                if d.stat.0 {
                    x87f64::X87_STATIC_RUNS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
                if d.short {
                    x87f64::X87_SHORT_RUNS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
                if let Some((_, _, ints)) = &d.g1 {
                    x87f64::X87_G1_RUNS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    x87f64::X87_G1_INTS
                        .fetch_add(*ints as u64, std::sync::atomic::Ordering::Relaxed);
                }
                x87f64::X87_NEON_JCC
                    .fetch_add(d.neon.0 as u64, std::sync::atomic::Ordering::Relaxed);
                x87f64::X87_NEON_FNSTSW
                    .fetch_add(d.neon.1 as u64, std::sync::atomic::Ordering::Relaxed);
                x87f64::X87_STATIC_STORES
                    .fetch_add(d.stat.1 as u64, std::sync::atomic::Ordering::Relaxed);
            }
        }
        if mutate != 0
            && let Some((p0, p1)) = chosen
        {
            t.mutate(p0, p1, mutate);
        }
        let grelocs = (!t.nopic).then(|| {
            let mut g = pooled(pool, &mut t.jit.xscr.out_grelocs);
            g.extend(t.grelocs.iter().map(|&p| p / 4));
            g
        });
        let insts_pure_ret = !insts.is_empty()
            && insts
                .last()
                .is_some_and(|(_, i, _)| i.op == Op::Ret && i.rep == Rep::None)
            && insts[..insts.len() - 1].iter().all(|(_, i, _)| {
                i.rep == Rep::None
                    && !matches!(
                        i.op,
                        Op::Jcc
                            | Op::Jmp
                            | Op::JmpInd
                            | Op::Call
                            | Op::CallInd
                            | Op::Ret
                            | Op::Retf
                            | Op::FarJmp
                            | Op::FarCall
                            | Op::Loop
                            | Op::Loope
                            | Op::Loopne
                            | Op::Jrcxz
                            | Op::Syscall
                            | Op::Int
                            | Op::Int3
                    )
            });
        t.give_scratch();
        let s = &mut t.jit.xscr;
        unpool(pool, &mut s.insts, insts);
        unpool(pool, &mut s.seg_start, seg_start);
        unpool(pool, &mut s.inl, inl);
        unpool(pool, &mut s.live_after, live_after);
        unpool(pool, &mut s.exit_live, exit_live);
        unpool(pool, &mut s.elide, elide);
        unpool(pool, &mut s.cls, cls);
        for &(lo, ref bytes) in &t.x64_heap_hashed {
            hash.inst(lo, bytes);
        }
        debug_assert!(
            t.pool_exhausted.is_none(),
            "pool-exhausted translation pass must be discarded, never placed"
        );
        debug_assert!(
            t.other_records
                || t.states.iter().all(|(_, st)| {
                    st.ymm_dirty == 0
                        && st.mm_dirty == 0
                        && st.se_owed == 0
                        && st.flags
                            == super::statemap::FlagsAt::Nzcv {
                                kind: NZCV as u8,
                                size: 8,
                                res: super::statemap::Loc::Reserved(FRES as u8),
                                aux: super::statemap::Loc::Reserved(FS1 as u8),
                            }
                }),
            "Out::other_records false with non-entry-carrier state record"
        );
        let pure_ret_leaf = !region
            && unit.is_none()
            && !t.loops
            && !cfg.single_step
            && !cfg.trace_blocks
            && !checked
            && !spin
            && cfg.block_spin == 0
            && native.is_none()
            && t.out_slots.is_empty()
            && t.out_ics.is_empty()
            && t.out_conts.is_empty()
            && insts_pure_ret;
        return Ok(Out {
            code: t.a.code,
            #[cfg(feature = "test-hooks")]
            fin: t.fin,
            ninsts: n,
            nhelpers: t.nhelpers,
            flags_calls,
            guest_lo: lo,
            guest_end: hi.max(end),
            bounds: t.bounds,
            states: t.states,
            other_records: t.other_records,
            deps: t.deps,
            body,
            hash: hash.0,
            hashed: hash.1,
            relocs: t.relocs,
            hrelocs: t.hrelocs,
            slots: t.out_slots,
            grelocs,
            tags: t.a.tags.take().unwrap_or_default(),
            zone_entry,
            zone_x: t.zone_x,
            bcond_slots: t.bcond_slots,
            conts: t.out_conts,
            ics: t.out_ics,
            ic_skips: t.out_ic_skips,
            loops: t.loops,
            pure_ret_leaf,
            loop_head: t.loop_head.map(|h| h as u32),
            checked,
            region,
            unit: unit.is_some(),
            inl_big,
            ic_inl_used: !ic_inl_sites.is_empty(),
            dead_check_end,
        });
    }
}

/// Blocks translated again without state records because they broke the construction rule
/// (`Config::statemap`, jit/statemap.rs `check`; should stay 0, and debug builds stop there).
pub static STATEMAP_RETRIES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// `Config::statemap`: translations made again with an instruction canonical at its start.
pub static STATEMAP_EAGER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// The blocks among them (each block's first such translation).
pub static STATEMAP_EAGER_BLOCKS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
/// Blocks translated again without deferred runs because one did not hold (should stay 0;
/// tests/nan_defer.rs).
pub static DEFER_RETRIES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Self-loop blocks placed with a loop head holding YMM upper-half copies
/// (`Config::ycache_loop`).
pub static YCACHE_LOOP_HEADS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Self-loop blocks placed with a steady copy of their body (`Config::loop_steady`).
pub static LOOP_STEADY: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// `Config::loop_steady`: blocks translated again without the copy because it ended in
/// another state than it began in (its back edge then went through the entry).
pub static LOOP_STEADY_DROPPED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// `Config::loop_steady`: blocks translated again without the copy because its records broke
/// the construction rule (statemap.rs `check`; should stay 0).
pub static LOOP_STEADY_RETRIES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Deferred runs translated (both passes).
pub static DEFER_RUNS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Fall-through superblocks translated (`Config::fallsb`), the Jccs they went on after to a side
/// exit and to the entry (`Config::fallsb_back`), their guest instructions, and the superblocks
/// translated again as blocks for LOOPSTEADY ([`steady_candidate`]).
pub static FALLSB_BLOCKS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static FALLSB_EXITS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static FALLSB_BACK: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static FALLSB_INSTS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static FALLSB_STEADY: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Translations where FALLSB stood down because code is rewritten often (`Config::fallsb_churn`):
/// candidates gated off before a unit forms or a Jcc is seen, a retry counted again.
pub static FALLSB_CHURN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Tier-1 local regions translated (`Config::region_max`), their out-of-line paths, their
/// guest instructions (a duplicated path's counted again) and their forks that leave through a
/// slot.
pub static REGIONS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static REGION_PATHS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static REGION_INSTS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static REGION_SIDE_EXITS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Translations that would have been tier-1 region candidates but lie outside every mapped PE
/// image (`Jit::in_image`).
pub static REGION_OFF_IMAGE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// ... and those in an image whose entry no branch after it comes back to ([`loops_to`]).
pub static REGION_NO_LOOP: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// `Config::call_inline`: direct CALL sites translated with their callee inline.
pub static CALLINL_SITES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// ... and their RETs whose popped address was not the CALL's return address (counted under
/// `Config::count_ind` only; a tier-1 block's, [`CALLINL_UNIT_MISSES`] a unit's).
pub static CALLINL_MISSES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// `Config::call_inline_unit`: the sites among [`CALLINL_SITES`] that function units hold
/// (counted when the unit is translated), and their guards' misses (`Config::count_ind`).
pub static CALLINL_UNIT_SITES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static CALLINL_UNIT_MISSES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// `Config::call_inline_x87`: the sites among [`CALLINL_SITES`] whose callee holds x87 code.
pub static CALLINL_X87_SITES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// `Config::call_inline_big`: the tier-1 sites among [`CALLINL_SITES`] inlined by the big-leaf
/// rule (longer than `Config::call_inline_max` or the block's room).
pub static CALLINL_BIG_SITES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// `Config::ic_callinl`: guarded monomorphic-IC `CallInd` sites translated with
/// their leaf callee inline.
pub static IC_CALLINL_SITES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// `Config::ic_callinl`: target-mismatch guard misses on guarded inlined `CallInd`
/// sites (counted under `Config::count_ind`).
pub static IC_CALLINL_MISSES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// `Config::ic_callinl_deopt`: guarded inlined `CallInd` sites
/// deoptimized back to a plain IC after reaching the per-site miss threshold.
pub static IC_CALLINL_DEOPTS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// `Config::ic_callinl_deopt`: `data::IC_DEOPT` slots currently in use across live
/// `Jit` instances (sum of `ic_deopt_meta.len()` committed by `maybe_ic_inline`; cap is
/// `IC_DEOPT_SLOTS` per `Jit`, no recycling).
pub static IC_CALLINL_DEOPT_SLOTS_USED: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
/// `Config::ic_callinl_deopt`: guarded inlined `CallInd` sites compiled under
/// `ic_callinl_deopt > 0` that got no deopt slot because all `IC_DEOPT_SLOTS` (4096) slots
/// were already in use.
pub static IC_CALLINL_NOSLOT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Debug-build invariant check for J4 (`Op::CallInd` under `Inl::CallInd`) and J2a (`Op::Ret`
/// with hoisted `ring_pop`): verifies no word in `words` writes any register in `regs` or is a
/// `BL`/`BLR`, except an optional recognised `stp`/`ldp` save/restore bracket around a
/// `HostSlot::Materialize` helper call (inside which `RING` must still never be written).
/// `base_byte` is the byte offset of `words[0]` in the block so `reloc` BL placeholders (`0`
/// recorded in `relocs`) are recognised only inside the Materialize bracket.
/// Returns `Ok(())` or `Err((word_idx, word))` for the first offending word.
#[cfg(any(debug_assertions, test))]
pub(crate) fn check_preserved_err(
    words: &[u32],
    base_byte: usize,
    relocs: &[(u32, bool, usize)],
    regs: &[R],
    allow_materialize: bool,
    allow_stub_bl: Option<usize>,
) -> Result<(), (usize, u32)> {
    let one = |f: fn(&mut Asm)| -> u32 {
        let mut a = Asm::new();
        f(&mut a);
        a.code[0]
    };
    let stp_save_t = one(|a| a.stp_pre(T0, T1, a64::SP, -32));
    let stp_save_x = one(|a| a.stp(X16, X17, a64::SP, 16));
    let ldp_rest_x = one(|a| a.ldp(X16, X17, a64::SP, 16));
    let ldp_rest_t = one(|a| a.ldp_post(T0, T1, a64::SP, 32));
    let ldr_mat = one(|a| a.ldr_uoff(8, T0, TBL, super::HostSlot::Materialize.off()));

    let mut i = 0;
    while i < words.len() {
        if allow_materialize
            && i + 1 < words.len()
            && words[i] == stp_save_t
            && words[i + 1] == stp_save_x
        {
            let Some(rel_j) = words[i + 2..]
                .windows(2)
                .position(|w| w[0] == ldp_rest_x && w[1] == ldp_rest_t)
            else {
                return Err((i, words[i]));
            };
            let body = &words[i + 2..i + 2 + rel_j];
            let mut saw_mat = false;
            let mut bls = 0usize;
            for (k, &w) in body.iter().enumerate() {
                let idx = i + 2 + k;
                if w == ldr_mat {
                    saw_mat = true;
                }
                if a64::is_blr(w) {
                    return Err((idx, w));
                }
                let is_reloc_bl = w == 0
                    && relocs
                        .iter()
                        .any(|&(p, bl, _)| bl && p as usize == base_byte + idx * 4);
                if a64::is_bl(w) || is_reloc_bl {
                    bls += 1;
                    continue;
                }
                if regs
                    .iter()
                    .copied()
                    .filter(|&r| !matches!(r, T0 | T1 | X16 | X17))
                    .any(|r| a64::may_write_x(w, r))
                {
                    return Err((idx, w));
                }
            }
            if !saw_mat || bls != 1 {
                return Err((i, words[i]));
            }
            i = i + 2 + rel_j + 2;
            continue;
        }
        let w = words[i];
        // A relocated BL to a pure register-only stub explicitly permitted here (e.g.
        // `Stubs::carrier_dyn`, which writes only FS1/FS2/X17/NZCV/X30 and preserves
        // X16/T0/T1/RING).
        let is_allowed_stub_bl = allow_stub_bl.is_some_and(|stub| {
            w == 0
                && relocs
                    .iter()
                    .any(|&(p, bl, tgt)| bl && tgt == stub && p as usize == base_byte + i * 4)
        });
        if is_allowed_stub_bl {
            i += 1;
            continue;
        }
        if a64::is_bl(w) || a64::is_blr(w) || regs.iter().any(|&r| a64::may_write_x(w, r)) {
            return Err((i, w));
        }
        i += 1;
    }
    Ok(())
}

#[cfg(test)]
pub(crate) fn check_preserved(words: &[u32], regs: &[R], allow_materialize: bool) -> bool {
    check_preserved_err(words, 0, &[], regs, allow_materialize, None).is_ok()
}

/// Counts inlined call sites ([`CALLINL_SITES`], [`CALLINL_UNIT_SITES`], [`CALLINL_X87_SITES`]).
fn count_inlined(sites: &[(usize, usize)], insts: &[(u64, Inst, bool)], unit: bool) {
    use std::sync::atomic::Ordering::Relaxed;
    let n = sites.len() as u64;
    CALLINL_SITES.fetch_add(n, Relaxed);
    if unit {
        CALLINL_UNIT_SITES.fetch_add(n, Relaxed);
    }
    let x87 = sites
        .iter()
        .filter(|&&(c, r)| insts[c..r].iter().any(|x| matches!(x.1.op, Op::X87(_))))
        .count();
    CALLINL_X87_SITES.fetch_add(x87 as u64, Relaxed);
}

/// Whether [`carrier_known`] handles `known` inline (no helper call, writes only FRES/FS1/FS2/
/// X17/NZCV; used by `Op::Ret` under `Config::ret_hoist` to verify `ring_pop` can be hoisted).
fn carrier_known_handles(known: Option<(u64, u8)>) -> bool {
    matches!(
        known,
        Some((
            NZCV | SUB | ADD | INC | DEC | LOGIC | ADC | SBB | SHL | SHR | SAR | MATERIALIZED,
            _
        ))
    )
}

/// Shared ADD/SUB/INC/DEC carrier emission used by both [`carrier_known`] and
/// [`carrier_dyn_stub`]. Writes FS1, FS2 (for 8/16-bit), X17 and NZCV.
fn carrier_addsub_words(a: &mut Asm, kind: u64, s: u8, held: Option<u64>) {
    let add = matches!(kind, ADD | INC);
    if held == Some(kind) || s >= 4 {
        if held != Some(kind) {
            if add {
                a.cmn(s == 8, FS1, FS2);
            } else {
                a.cmp(s == 8, FS1, FS2);
            }
        }
        a.eor(true, FS1, FS1, FS2);
    } else {
        // (8/16 bits: the compare at the top, as Tr::cmp_sized)
        let sh = 64 - 8 * s as u32;
        a.lsl_imm(true, X17, FS1, sh);
        a.eor(true, FS1, FS1, FS2);
        a.lsl_imm(true, FS2, FS2, sh);
        if add {
            a.cmn(true, X17, FS2);
        } else {
            a.cmp(true, X17, FS2);
        }
    }
    match kind {
        ADD => a.cfinv(),
        INC | DEC => {
            // CF is the one RFLAGS holds (crate::flags `set_incdec`)
            a.ldr_uoff(8, X17, ST, off::RFLAGS);
            let ok = a.eor_imm(true, X17, X17, 1);
            debug_assert!(ok);
            a.rmif(X17, 63, 0b0010);
        }
        _ => {}
    }
}

/// Shared SHL/SHR/SAR carrier emission used by both [`carrier_known`] and [`carrier_dyn_stub`].
/// CF into X17, N and Z from the result, then C = NOT CF and V = OF by RMIF (OF: SHL's sign of
/// the result ^ CF, SHR's sign of the operand, SAR's 0); AF clear. Writes FS1, FS2, X17 and NZCV.
fn carrier_shift_words(a: &mut Asm, kind: u64, s: u8) {
    if kind == SAR {
        sar_cf_words(a, s, FS2);
    } else {
        cf_of_kind_words(a, kind, s);
    }
    if s >= 4 {
        a.cmp_imm(s == 8, FRES, 0);
    } else {
        a.lsl_imm(true, FS2, FRES, 64 - 8 * s as u32);
        a.cmp_imm(true, FS2, 0);
    }
    if kind != SAR {
        let sign = 8 * s as u32 - 1;
        a.ubfx(true, FS2, if kind == SHL { FRES } else { FS1 }, sign, 1);
        if kind == SHL {
            a.eor(true, FS2, FS2, X17);
        }
    }
    let ok = a.eor_imm(false, X17, X17, 1);
    debug_assert!(ok);
    if kind == SAR {
        a.rmif(X17, 63, 0b0011);
    } else {
        a.orr_lsl(true, FS2, FS2, X17, 1);
        a.rmif(FS2, 0, 0b0011);
    }
    a.mov(true, FS1, FRES);
}

/// NZCV-CARRIER: the carrier (FLAGS-CONTRACT.md §1) from the record of `known` kind in the lazy
/// registers: tier 1's [`Tr::carrier_out`] words for a kind known at translation time, and tier
/// 2's at a region's exit to tier 1 (tier2/lower.rs carrier_exit). `held`: host NZCV holds the
/// producer's flags in its host op's form. Writes FRES, FS1, FS2, X17 and NZCV. False (no word):
/// a kind known only at run time ([carrier_dynamic]) or a rare one.
pub(crate) fn carrier_known(a: &mut Asm, known: Option<(u64, u8)>, held: Option<u64>) -> bool {
    match known {
        Some((NZCV, _)) => a.msr_nzcv(FS2),
        Some((kind @ (SUB | ADD | INC | DEC), s)) => carrier_addsub_words(a, kind, s, held),
        Some((LOGIC, s)) => {
            if held == Some(LOGIC) {
                // (ANDS / TST left C clear: CF = 0 is C set)
                a.cfinv();
            } else if s >= 4 {
                a.cmp_imm(s == 8, FRES, 0);
            } else {
                a.lsl_imm(true, X17, FRES, 64 - 8 * s as u32);
                a.cmp_imm(true, X17, 0);
            }
            a.mov(true, FS1, FRES);
        }
        // (host NZCV still the record's ADCS / SBCS, Tr::adc_sbb_nzcv: C = CF after ADCS, NOT CF
        // after SBCS; AF's source a ^ b)
        Some((ADC, s)) if s >= 4 && held == Some(ADD) => {
            a.eor(true, FS1, FS1, FS2);
            a.cfinv();
        }
        Some((SBB, s)) if s >= 4 && held == Some(SUB) => a.eor(true, FS1, FS1, FS2),
        Some((kind @ (ADC | SBB), s)) => {
            // C from the carry-in (bit 0 of r - a - b, of a - b - r for SBB; SBCS takes NOT
            // borrow), then the operation again with it; AF's source a ^ b
            let adc = kind == ADC;
            if adc {
                a.sub(false, X17, FRES, FS1);
                a.sub(false, X17, X17, FS2);
            } else {
                a.sub(false, X17, FS1, FS2);
                a.sub(false, X17, X17, FRES);
                let ok = a.eor_imm(false, X17, X17, 1);
                debug_assert!(ok);
            }
            a.rmif(X17, 63, 0b0010);
            if s >= 4 {
                if adc {
                    a.adcs(s == 8, ZR, FS1, FS2);
                } else {
                    a.sbcs(s == 8, ZR, FS1, FS2);
                }
                a.eor(true, FS1, FS1, FS2);
            } else {
                // (8/16 bits at the top, the bits below set so that the carry-in crosses
                // into the operation: Z from the result afterwards)
                let sh = 64 - 8 * s as u32;
                let low = (1u64 << sh) - 1;
                a.lsl_imm(true, X17, FS1, sh);
                let ok = a.orr_imm(true, X17, X17, low);
                debug_assert!(ok);
                a.eor(true, FS1, FS1, FS2);
                a.lsl_imm(true, FS2, FS2, sh);
                if adc {
                    a.adcs(true, ZR, X17, FS2);
                } else {
                    let ok = a.orr_imm(true, FS2, FS2, low);
                    debug_assert!(ok);
                    a.sbcs(true, ZR, X17, FS2);
                }
                a.lsl_imm(true, X17, FRES, sh);
                a.clz(true, X17, X17);
                a.rmif(X17, 4, 0b0100);
            }
            if adc {
                a.cfinv();
            }
        }
        Some((kind @ (SHL | SHR | SAR), s)) => carrier_shift_words(a, kind, s),
        Some((MATERIALIZED, _)) => carrier_from_rflags(a),
        _ => return false,
    }
    true
}

/// NZCV-CARRIER: the carrier from a record whose kind is known only at run time, the common
/// kinds inline before the caller's rarer ones: the carrier's record form (NZCV), SUB and
/// LOGIC at any size (FOP >> 5 is 8 * size for a kind below 32; a shift by its negation, mod
/// 64, puts the operation's top bit at bit 63). Leaves `X17 = FOP & 0xff` on fall-through (used
/// by [`carrier_dyn_stub`] under `Config::carrier_dyn_ext`). Returns the branches to the end;
/// the caller's path for the other kinds follows. Writes FS1, FS2, X17 and NZCV.
pub(crate) fn carrier_dynamic(a: &mut Asm) -> Vec<usize> {
    const {
        assert!(
            ADD < 32
                && SUB < 32
                && LOGIC < 32
                && INC < 32
                && DEC < 32
                && SHL < 32
                && SHR < 32
                && SAR < 32
        );
    };
    let mut done = Vec::new();
    a.cmp_imm(true, FOP, NZCV_OP as u32);
    let next = a.bcond_fwd(Cond::Ne);
    a.msr_nzcv(FS2);
    done.push(a.bcond_fwd(Cond::Al));
    let here = a.pos();
    a.fix_bcond(next, here);
    let ok = a.and_imm(false, X17, FOP, 0xff);
    debug_assert!(ok);
    a.cmp_imm(false, X17, SUB as u32);
    let next = a.bcond_fwd(Cond::Ne);
    a.lsr_imm(true, X17, FOP, 5);
    a.sub(true, X17, ZR, X17);
    a.eor(true, FS1, FS1, FS2);
    a.lslv(true, FS2, FS2, X17);
    a.lslv(true, X17, FS1, X17);
    a.eor(true, X17, X17, FS2);
    a.cmp(true, X17, FS2);
    done.push(a.bcond_fwd(Cond::Al));
    let here = a.pos();
    a.fix_bcond(next, here);
    a.cmp_imm(false, X17, LOGIC as u32);
    let next = a.bcond_fwd(Cond::Ne);
    a.lsr_imm(true, X17, FOP, 5);
    a.sub(true, X17, ZR, X17);
    a.lslv(true, X17, FRES, X17);
    a.cmp_imm(true, X17, 0);
    a.mov(true, FS1, FRES);
    done.push(a.bcond_fwd(Cond::Al));
    let here = a.pos();
    a.fix_bcond(next, here);
    done
}

/// Shared, register-only JIT stub (`Stubs::carrier_dyn`, `Config::carrier_dyn_ext`): converts
/// 32/64-bit `SAR`, `ADD`, `SHL`, `DEC`, `INC` and `SHR` lazy records into the NZCV carrier
/// using the exact shared emitters of [`carrier_known`] (`carrier_shift_words` and
/// `carrier_addsub_words` with `held = None`).
///
/// Contract: entered via `BL` with `w17 = FOP & 0xff`, `FOP`/`FRES`/`FS1`/`FS2` holding the
/// lazy record and `ST` valid (read for `RFLAGS.CF` by `INC`/`DEC`; never accesses guest memory
/// or stack). Writes only `FS1`, `FS2`, `X17`, `NZCV` and `X30` (from `BL`); preserves `FOP`,
/// `FRES`, `T0`, `T1`, `X16` and `AD`. Returns with `w17 = 1` on handled (preserving `NZCV`)
/// or `w17 = 0` on fall-through (leaving `FOP`/`FRES`/`FS1`/`FS2` untouched for the caller's
/// `HostSlot::Materialize` path).
pub(crate) fn carrier_dyn_stub(a: &mut Asm) {
    let mut handled = Vec::new();
    let mut fall = Vec::new();
    // Ordered by measured dynamic frequency across a video encoder and an i386 game
    for kind in [SAR, ADD, SHL, DEC, INC, SHR] {
        a.cmp_imm(false, X17, kind as u32);
        let next = a.bcond_fwd(Cond::Ne);
        a.cmp_imm(true, FOP, (kind | (4 << 8)) as u32);
        let try8 = a.bcond_fwd(Cond::Ne);
        if matches!(kind, ADD | INC | DEC) {
            carrier_addsub_words(a, kind, 4, None);
        } else {
            carrier_shift_words(a, kind, 4);
        }
        handled.push(a.bcond_fwd(Cond::Al));
        let here = a.pos();
        a.fix_bcond(try8, here);
        a.cmp_imm(true, FOP, (kind | (8 << 8)) as u32);
        fall.push(a.bcond_fwd(Cond::Ne));
        if matches!(kind, ADD | INC | DEC) {
            carrier_addsub_words(a, kind, 8, None);
        } else {
            carrier_shift_words(a, kind, 8);
        }
        handled.push(a.bcond_fwd(Cond::Al));
        let here = a.pos();
        a.fix_bcond(next, here);
    }
    let not_handled = a.pos();
    for p in fall {
        a.fix_bcond(p, not_handled);
    }
    a.movz(false, X17, 0, 0);
    a.ret();
    let done = a.pos();
    for p in handled {
        a.fix_bcond(p, done);
    }
    a.movz(false, X17, 1, 0);
    a.ret();
}

/// The materialized RFLAGS word into the carrier (FlagM's RMIF): N/Z from SF/ZF (bits 7
/// and 6), V from OF (bit 11), C from NOT CF (bit 0); FRES = NOT PF (a one-bit value: its
/// low byte's parity is PF), FS1 = FRES ^ AF << 4.
pub(crate) fn carrier_from_rflags(a: &mut Asm) {
    a.ldr_uoff(8, X17, ST, off::RFLAGS);
    a.rmif(X17, 4, 0b1100);
    a.rmif(X17, 11, 0b0001);
    let ok = a.eor_imm(true, FS2, X17, 1);
    debug_assert!(ok);
    a.rmif(FS2, 63, 0b0010);
    a.ubfx(true, FRES, X17, 2, 1);
    let ok = a.eor_imm(true, FRES, FRES, 1);
    debug_assert!(ok);
    let ok = a.and_imm(true, FS1, X17, 0x10);
    debug_assert!(ok);
    a.eor(true, FS1, FS1, FRES);
}

/// X17 = CF of a lazy record of `kind` (ADC, SBB, SHL, SHR or SAR) at `size` from the lazy
/// registers: tier 1's [`Tr::cf_of_kind`] words, and tier 2's at a region's entry
/// (tier2/lower.rs entry_cf). Clobbers X16, X17 and AD.
pub(crate) fn cf_of_kind_words(a: &mut Asm, kind: u64, size: u8) {
    match kind {
        ADC | SBB => cf_carry_chain_words(a, kind == ADC, size),
        SHL => {
            let bits = 8 * size as u32;
            a.movz(false, X17, bits, 0);
            a.sub(true, X17, X17, FS2);
            a.lsrv(true, X17, FS1, X17);
            a.and_imm(false, X17, X17, 1);
            a.cmp_imm(true, FS2, bits);
            a.csel(true, X17, X17, ZR, Cond::Ls);
        }
        SHR => {
            a.sub_imm(true, X17, FS2, 1);
            a.lsrv(true, X17, FS1, X17);
            a.and_imm(false, X17, X17, 1);
            a.cmp_imm(true, FS2, 8 * size as u32);
            a.csel(true, X17, X17, ZR, Cond::Ls);
        }
        SAR => sar_cf_words(a, size, X16),
        _ => unreachable!("cf_of_kind: kind {kind}"),
    }
}

/// X17 = CF of a SAR record at `size` (the last bit out of the sign-extended operand),
/// `tmp` the second register it clobbers (X16, or FS2 where the record is spent).
fn sar_cf_words(a: &mut Asm, size: u8, tmp: R) {
    a.sub_imm(true, X17, FS2, 1);
    a.movz(false, tmp, 63, 0);
    a.cmp_imm(true, X17, 63);
    a.csel(true, X17, X17, tmp, Cond::Ls);
    if size == 8 {
        a.mov(true, tmp, FS1);
    } else {
        a.sxt(tmp, FS1, size);
    }
    a.asrv(true, tmp, tmp, X17);
    a.and_imm(false, X17, tmp, 1);
}

/// X17 = CF of ADC (`adc`) / SBB at `size` from the lazy registers ([`Tr::cf_carry_chain_body`]).
/// Clobbers X16, X17 and AD.
fn cf_carry_chain_words(a: &mut Asm, adc: bool, size: u8) {
    let sf = size == 8;
    if adc {
        a.sub(sf, X16, FRES, FS1);
        a.sub(sf, X16, X16, FS2);
        a.cmp(true, FRES, FS1);
    } else {
        a.sub(sf, X16, FS1, FS2);
        a.sub(sf, X16, X16, FRES);
        a.cmp(true, FS1, FS2);
    }
    if size < 4 {
        a.and_imm(false, X16, X16, if size == 1 { 0xff } else { 0xffff });
    }
    a.cset(false, X17, Cond::Lo);
    a.cset(false, AD, Cond::Eq);
    a.cmp_imm(true, X16, 0);
    a.csel(false, AD, AD, ZR, Cond::Ne);
    a.orr(false, X17, X17, AD);
}

/// Shared register-only JIT stub (`Stubs::save_cf`, `Config::save_cf_stub`): save the current
/// lazy record's CF into `[ST + off::RFLAGS]` for any producer kind (all 12 kinds in
/// `crate::flags::FlagState::cf`) at any width (1/2/4/8 bytes) with zero Rust helper calls.
/// Pure ARMv8.0 (M1 baseline).
///
/// Inputs: `FOP` (`kind | (size << 8)`), `FRES`, `FS1`, `FS2`, `ST`.
/// Clobbers: `X16`, `X17`, `T2`, `AD`, `NZCV`, and `X30` (return link).
/// Preserves: all guest GPRs, `FOP`/`FRES`/`FS1`/`FS2`, `ST`/`TBL`/`RING`/`SP`, and all `v0..v31`.
pub(crate) fn save_cf_stub(a: &mut Asm) {
    // Self-contained fast exit when RFLAGS already holds CF (MATERIALIZED, INC, DEC).
    let ok = a.and_imm(false, X16, FOP, 0xff);
    debug_assert!(ok);
    a.mov_imm(false, X17, 1 << MATERIALIZED | 1 << INC | 1 << DEC);
    a.lsrv(false, X17, X17, X16);
    let compute = a.tbz_fwd(false, X17, 0);
    a.ret();
    let here = a.pos();
    a.fix_tbz(compute, here);

    // Common width setup: X17 = bits = (FOP >> 8) * 8 ∈ {8, 16, 32, 64}; AD = sh = 64 - bits.
    a.lsr_imm(true, X17, FOP, 8);
    a.lsl_imm(true, X17, X17, 3);
    a.movz(false, AD, 64, 0);
    a.sub(true, AD, AD, X17);

    // Kind dispatch (frequency order: SUB, ADD, LOGIC, NZCV, SHR, SHL, SAR, ADC, SBB; else 0).
    a.cmp_imm(false, X16, SUB as u32);
    let br_sub = a.bcond_fwd(Cond::Eq);
    a.cmp_imm(false, X16, ADD as u32);
    let br_add = a.bcond_fwd(Cond::Eq);
    a.cmp_imm(false, X16, LOGIC as u32);
    let br_zero = a.bcond_fwd(Cond::Eq);
    a.cmp_imm(false, X16, NZCV as u32);
    let br_nzcv = a.bcond_fwd(Cond::Eq);
    a.cmp_imm(false, X16, SHR as u32);
    let br_shr = a.bcond_fwd(Cond::Eq);
    a.cmp_imm(false, X16, SHL as u32);
    let br_shl = a.bcond_fwd(Cond::Eq);
    a.cmp_imm(false, X16, SAR as u32);
    let br_sar = a.bcond_fwd(Cond::Eq);
    a.cmp_imm(false, X16, ADC as u32);
    let br_adc = a.bcond_fwd(Cond::Eq);
    a.cmp_imm(false, X16, SBB as u32);
    let br_sbb = a.bcond_fwd(Cond::Eq);

    let mut store = Vec::with_capacity(9);

    // LOGIC and unknown kinds: CF = 0
    let p = a.pos();
    a.fix_bcond(br_zero, p);
    a.movz(false, T2, 0, 0);
    store.push(a.bcond_fwd(Cond::Al));

    // SUB: unsigned (FS1 & mask) < (FS2 & mask) via left-shift by (64 - bits)
    let p = a.pos();
    a.fix_bcond(br_sub, p);
    a.lslv(true, X16, FS1, AD);
    a.lslv(true, X17, FS2, AD);
    a.cmp(true, X16, X17);
    a.cset(false, T2, Cond::Lo);
    store.push(a.bcond_fwd(Cond::Al));

    // ADD: unsigned (FRES & mask) < (FS1 & mask)
    let p = a.pos();
    a.fix_bcond(br_add, p);
    a.lslv(true, X16, FRES, AD);
    a.lslv(true, X17, FS1, AD);
    a.cmp(true, X16, X17);
    a.cset(false, T2, Cond::Lo);
    store.push(a.bcond_fwd(Cond::Al));

    // NZCV: CF = NOT C = ((FS2 >> 29) & 1) ^ 1
    let p = a.pos();
    a.fix_bcond(br_nzcv, p);
    a.ubfx(true, T2, FS2, 29, 1);
    let ok = a.eor_imm(true, T2, T2, 1);
    debug_assert!(ok);
    store.push(a.bcond_fwd(Cond::Al));

    // SHR: FS2 <= bits && ((FS1 >> (FS2 - 1)) & 1) != 0
    let p = a.pos();
    a.fix_bcond(br_shr, p);
    a.sub_imm(true, X16, FS2, 1);
    a.lsrv(true, T2, FS1, X16);
    let ok = a.and_imm(false, T2, T2, 1);
    debug_assert!(ok);
    a.cmp(true, FS2, X17);
    a.csel(true, T2, T2, ZR, Cond::Ls);
    store.push(a.bcond_fwd(Cond::Al));

    // SHL: FS2 <= bits && ((FS1 >> (bits - FS2)) & 1) != 0
    let p = a.pos();
    a.fix_bcond(br_shl, p);
    a.sub(true, X16, X17, FS2);
    a.lsrv(true, T2, FS1, X16);
    let ok = a.and_imm(false, T2, T2, 1);
    debug_assert!(ok);
    a.cmp(true, FS2, X17);
    a.csel(true, T2, T2, ZR, Cond::Ls);
    store.push(a.bcond_fwd(Cond::Al));

    // SAR: (sext(FS1, size) >> (FS2 - 1).min(63)) & 1 != 0
    let p = a.pos();
    a.fix_bcond(br_sar, p);
    a.lslv(true, X16, FS1, AD);
    a.asrv(true, X16, X16, AD);
    a.sub_imm(true, X17, FS2, 1);
    a.movz(false, AD, 63, 0);
    a.cmp_imm(true, X17, 63);
    a.csel(true, X17, X17, AD, Cond::Ls);
    a.asrv(true, T2, X16, X17);
    let ok = a.and_imm(false, T2, T2, 1);
    debug_assert!(ok);
    store.push(a.bcond_fwd(Cond::Al));

    // ADC: cin = (FRES - FS1 - FS2) & mask; r < a || (cin != 0 && r == a)
    let p = a.pos();
    a.fix_bcond(br_adc, p);
    a.sub(true, X16, FRES, FS1);
    a.sub(true, X16, X16, FS2);
    a.lslv(true, X16, X16, AD);
    a.lslv(true, X17, FRES, AD);
    a.lslv(true, T2, FS1, AD);
    a.cmp(true, X17, T2);
    a.cset(false, T2, Cond::Lo);
    a.cset(false, AD, Cond::Eq);
    a.cmp_imm(true, X16, 0);
    a.csel(false, AD, AD, ZR, Cond::Ne);
    a.orr(false, T2, T2, AD);
    store.push(a.bcond_fwd(Cond::Al));

    // SBB: cin = (FS1 - FS2 - FRES) & mask; a < b || (cin != 0 && a == b)
    let p = a.pos();
    a.fix_bcond(br_sbb, p);
    a.sub(true, X16, FS1, FS2);
    a.sub(true, X16, X16, FRES);
    a.lslv(true, X16, X16, AD);
    a.lslv(true, X17, FS1, AD);
    a.lslv(true, T2, FS2, AD);
    a.cmp(true, X17, T2);
    a.cset(false, T2, Cond::Lo);
    a.cset(false, AD, Cond::Eq);
    a.cmp_imm(true, X16, 0);
    a.csel(false, AD, AD, ZR, Cond::Ne);
    a.orr(false, T2, T2, AD);

    // Whole-word RMW of RFLAGS bit 0 (avoids store-forwarding stalls on 64-bit RFLAGS loads).
    let st_pos = a.pos();
    for p in store {
        a.fix_bcond(p, st_pos);
    }
    a.ldr_uoff(8, X17, ST, off::RFLAGS);
    a.bfi(true, X17, T2, 0, 1);
    a.str_uoff(8, X17, ST, off::RFLAGS);
    a.ret();
}

/// `Config::region_max`: does a direct branch in the code from `rip` on come back to `rip`, a
/// loop a region closes? Bytes that encode such a branch, then a linear decode of at most
/// [`REGION_LOOP_SCAN`] instructions inside
/// [`REGION_WINDOW`], which ends at a return or jump that no forward branch seen so far
/// passes (the code after it is not reached from `rip` that way), or at unreadable code.
fn loops_to(rip: u64, bits32: bool) -> bool {
    // first the bytes, cheaply: a Jcc or JMP encoding (rel8, rel32) anywhere in the first
    // [`REGION_LOOP_BYTES`] whose target is `rip`; most entries have none and stop here
    let page_end = (rip | 0xfff) + 1;
    let mut len = (page_end - rip).min(REGION_LOOP_BYTES as u64) as usize;
    if len < REGION_LOOP_BYTES && code_avail(page_end) == decode::MAX_LEN {
        len = REGION_LOOP_BYTES;
    }
    let mut bytes = [0u8; REGION_LOOP_BYTES];
    if !super::xcopy::copy(&mut bytes[..len], rip) {
        return false;
    }
    let b = &bytes[..len];
    let wrap = if bits32 { u32::MAX as u64 } else { u64::MAX };
    let rel32 = |p: usize| i32::from_le_bytes([b[p], b[p + 1], b[p + 2], b[p + 3]]) as i64 as u64;
    let back = |p: usize, len: u64, rel: u64| {
        (rip + p as u64).wrapping_add(len).wrapping_add(rel) & wrap == rip
    };
    // (a rel8 branch reaches back at most 126 bytes)
    if !(0..len).any(|p| match b[p] {
        0x70..=0x7f | 0xeb => p < 127 && p + 2 <= len && back(p, 2, b[p + 1] as i8 as i64 as u64),
        0xe9 => p + 5 <= len && back(p, 5, rel32(p + 1)),
        0x0f => p + 6 <= len && (0x80..=0x8f).contains(&b[p + 1]) && back(p, 6, rel32(p + 2)),
        _ => false,
    }) {
        return false;
    }
    // then the instructions, to tell a real branch from bytes that only look like one
    let (mut addr, mut reach) = (rip, rip);
    for _ in 0..REGION_LOOP_SCAN {
        let avail = code_avail(addr);
        let mut buf = [0u8; 16];
        if avail == 0 || !super::xcopy::copy(&mut buf[..avail], addr) {
            return false;
        }
        let Ok(i) = decode::decode_mode(&buf[..avail], addr, bits32) else {
            return false;
        };
        let next = addr + i.len as u64;
        if matches!(i.op, Op::Jcc | Op::Jmp) && i.target == rip {
            return true;
        }
        if matches!(
            i.op,
            Op::Jcc | Op::Jmp | Op::Loop | Op::Loope | Op::Loopne | Op::Jrcxz
        ) && i.target > addr
            && i.target - rip < REGION_WINDOW
        {
            reach = reach.max(i.target);
        }
        if matches!(
            i.op,
            Op::Jmp | Op::JmpInd | Op::Ret | Op::Retf | Op::Int3 | Op::Ud2 | Op::Hlt
        ) && next > reach
            || next - rip >= REGION_WINDOW
        {
            return false;
        }
        addr = next;
    }
    false
}

/// [`loops_to`]'s budgets: the instructions it decodes from a region's entry at most, and the
/// bytes it looks through for a branch back to the entry first.
const REGION_LOOP_SCAN: usize = 64;
const REGION_LOOP_BYTES: usize = 512;

/// `Config::region_max`: how far past a region's entry a forward Jcc target may start a path
/// of it (else a side exit), and how many paths a region has at most.
const REGION_WINDOW: u64 = 4096;
const REGION_PATHS_MAX: usize = 32;

/// `Config::loop_steady`: the first body's back edge into the steady copy (its B.cond) and the
/// state the copy starts in: the pending record, and the MMX run's state (`Tr::mmx_run`,
/// `Tr::mmx_se`); everything else canonical.
#[derive(Clone, Copy)]
struct Steady {
    pend: flags2::Pend,
    fop_stale: bool,
    mmx: (bool, u16),
    bc: usize,
}

/// `Config::region_max` / `Config::unit_cap`: what a path starts from, the state after its
/// fork (the lazy-flags producer, NZCV's, the YMM upper halves known zero, the YMM pool, the
/// fence flag, and under `Config::unit_flags2` the pending FLAGS2 producer).
#[derive(Clone, Copy)]
pub(super) struct PathState {
    known: Option<(u64, u8)>,
    nzcv: Option<u64>,
    hi_zero: u16,
    yc: avx::YCache,
    prev_fence: bool,
    f2: Option<flags2::Pend>,
    fop_stale: bool,
}

/// `Config::call_inline`: what a block's instruction is to the inlining, by its index. A CALL
/// whose callee follows it and that callee's RET (with the CALL's return address, where the
/// block goes on) go on, as a threaded jump does.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Inl {
    Plain,
    Call,
    CallInd(u64, Option<u32>),
    Ret(u64),
    RetInd(u64),
}

/// [`inl_leaf`]'s callee: each instruction's address, decoding and bytes.
type LeafBody = Vec<(u64, Inst, [u8; 16])>;

/// `Config::call_inline` (and `Config::call_inline_unit`, translate/unit.rs): the callee at
/// `target` of a direct CALL, decoded (address, instruction, bytes), when it is a leaf a block
/// may hold: straight-line code ending in RET or RET imm16 (no POPF, MMX, REP string op, and
/// x87 only under `Config::call_inline_x87`), at most `room` instructions and
/// `Config::call_inline_max`, each on verified pages and none given up, no exit, native binding or poll loop at any of its addresses, none
/// of its bytes among `held`'s, and the block's extent `(lo, hi)` with it within
/// WIDE_PAGES / 2. A longer leaf of at most `big` instructions (`Config::call_inline_big`, its
/// own budget, whatever `room` is; 0 none) qualifies when it starts in a mapped PE image, every
/// host page it lies in is read-only and unwritten (`smc::read_only_unwritten`) and fewer than
/// INL_COPIES_MAX live blocks hold a copy of it (the answer's bool: it took that rule). The bytes decoded are noted for the persistent
/// cache, also when the callee is refused (and a page not verified yet limits the translation).
#[allow(
    clippy::too_many_arguments,
    reason = "the decode loop's own state, borrowed for the pre-scan"
)]
fn inl_leaf(
    jit: &mut Jit,
    cfg: &Config,
    win: &mut super::xcopy::Window,
    ok_pages: &mut [u64; 2],
    held: &[(u64, Inst, bool)],
    target: u64,
    room: usize,
    big: usize,
    (mut lo, mut hi): (u64, u64),
    spin_on: bool,
) -> Option<(LeafBody, bool)> {
    let small = (cfg.call_inline_max as usize).min(room);
    if jit.is_native(target) {
        return None;
    }
    // Config::call_inline_big: image code with room for another copy
    let big = if big > small
        && jit.in_image(target)
        && jit
            .inl_copies
            .get(&target)
            .is_none_or(|&n| n < super::INL_COPIES_MAX)
    {
        big
    } else {
        0
    };
    let max = small.max(big);
    let mut body = Vec::new();
    let mut a = target;
    while body.len() < max {
        if jit.is_exit(a)
            || jit.native_at(a).is_some()
            || spin_on && jit.spin_heads.contains(&a)
            || cfg.given_up_checks && super::smc::given_up_inst(a)
        {
            return None;
        }
        // (probed whatever fault::guest_faults_on says, as the region scan's look-ahead: the
        // callee lies outside the flow the block has read, and a copy without the guest fault
        // handler faults for real)
        let mut avail = decode::MAX_LEN;
        let (p0, p1) = (a >> 12, (a + decode::MAX_LEN as u64 - 1) >> 12);
        if !ok_pages.contains(&p0) || !ok_pages.contains(&p1) {
            avail = code_avail(a);
            if avail == 0 {
                return None;
            }
            if avail == decode::MAX_LEN {
                *ok_pages = [p0, p1];
            }
        }
        let mut buf = [0u8; 16];
        buf[..avail].copy_from_slice(win.bytes(a, avail)?);
        let Ok(i) = decode::decode_mode(&buf[..avail], a, cfg.bits32) else {
            if jit.track_reads {
                jit.read_note(a, &buf[..avail]);
            }
            return None;
        };
        let end = a + i.len as u64;
        if jit.track_reads {
            jit.read_note(a, &buf[..i.len as usize]);
        }
        if !super::exec::verified(a) || !super::exec::verified(end - 1) {
            if jit.track_reads {
                jit.dry_limited = true;
            }
            return None;
        }
        let ret = i.op == Op::Ret;
        if !ret
            && (i.is_block_end()
                || i.op == Op::Popf
                || matches!(i.op, Op::X87(_)) && !cfg.call_inline_x87
                || crate::interp::mmx::is_mmx(&i)
                || i.rep != Rep::None
                    && matches!(i.op, Op::Movs | Op::Stos | Op::Lods | Op::Cmps | Op::Scas))
            || held
                .iter()
                .any(|(b, j, _)| a < b + j.len as u64 && *b < end)
        {
            return None;
        }
        lo = lo.min(a);
        hi = hi.max(end);
        body.push((a, i, buf));
        if ret {
            // (a big leaf: every host page it lies in was read-only when tracked and never
            // written, or is untracked and read-only now)
            let mut seen = u64::MAX;
            let mask = !(super::smc::page_size() - 1);
            let big = body.len() > small;
            let pages_ok = !big
                || body
                    .iter()
                    .flat_map(|(x, j, _)| [*x, x + j.len as u64 - 1])
                    .all(|x| {
                        x & mask == seen || {
                            seen = x & mask;
                            super::smc::read_only_unwritten(x)
                        }
                    });
            return (pages_ok && (hi - 1) / 4096 - lo / 4096 < super::WIDE_PAGES / 2)
                .then_some((body, big));
        }
        a = end;
    }
    None
}

/// Whether a far `Config::ic_callinl` leaf (more than `WIDE_PAGES / 2` pages from the caller)
/// can safely be tracked through `Block::ahead` without `publish()` refusing it as `lost`.
fn ic_far_leaf_ok(jit: &Jit, body: &LeafBody) -> bool {
    jit.smc_id.is_none()
        || body.iter().all(|(a, j, _)| {
            let e = *a + j.len as u64 - 1;
            !super::smc::given_up(*a)
                && !super::smc::given_up(e)
                && !super::smc::untracked_writable(*a)
                && !super::smc::untracked_writable(e)
        })
}

/// `Config::ic_callinl`: check whether `target` is an eligible short leaf using
/// the existing [`inl_leaf`] scanner before dropping and recompiling a hot `CallInd` caller.
pub(super) fn can_ic_inline_leaf(
    jit: &mut Jit,
    target: u64,
    (caller_lo, caller_hi): (u64, u64),
) -> bool {
    let cfg = jit.cfg;
    let mut win = super::xcopy::Window::default();
    let mut ok_pages = [u64::MAX; 2];
    let spin_on = cfg.spinwait && !cfg.single_step && !cfg.interp_only;
    let room = (cfg.call_inline_max as usize).min(cfg.max_block_insts);
    let Some((body, _)) = inl_leaf(
        jit,
        &cfg,
        &mut win,
        &mut ok_pages,
        &[],
        target,
        room,
        0,
        (target, target.saturating_add(1)),
        spin_on,
    ) else {
        return false;
    };
    let leaf_lo = body.iter().map(|(a, _, _)| *a).min().unwrap_or(target);
    let leaf_hi = body
        .iter()
        .map(|(a, j, _)| *a + j.len as u64)
        .max()
        .unwrap_or(target);
    let near =
        (caller_hi.max(leaf_hi) - 1) / 4096 - caller_lo.min(leaf_lo) / 4096 < super::WIDE_PAGES / 2;
    near || ic_far_leaf_ok(jit, &body)
}

impl Tr<'_> {
    /// A long block given up for its size (`Config::max_block_insts_simd`), to be translated
    /// again at `Config::max_block_insts`: as [`Tr::unit_give_up`], counted as a long block's.
    fn long_give_up(&mut self, harena0: usize, ahead0: usize) {
        self.drop_translation(harena0, ahead0);
        if counted() {
            BLOCK_LONG_GIVEUP.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }

    /// Hand the Jit's buffers back before the block is translated again.
    fn give_back(&mut self) {
        let mut r = std::mem::take(&mut self.relocs);
        r.clear();
        self.jit.reloc_buf = r;
        if self.cfg.xlate_pool {
            self.jit.code_buf = std::mem::take(&mut self.a.code);
        }
        self.give_scratch();
    }

    /// [`Config::xlate_pool`]: the room of the working vectors no [`Out`] carries back into
    /// the Jit ([`Scratch`]).
    fn give_scratch(&mut self) {
        let on = self.cfg.xlate_pool;
        let s = &mut self.jit.xscr;
        unpool(on, &mut s.slots, std::mem::take(&mut self.slots));
        unpool(on, &mut s.conts, std::mem::take(&mut self.conts));
        unpool(on, &mut s.faults, std::mem::take(&mut self.faults));
        unpool(on, &mut s.ymarks, std::mem::take(&mut self.ymarks));
        unpool(on, &mut s.grelocs, std::mem::take(&mut self.grelocs));
    }

    /// Flag `(reads, writes)` at instruction `a` for `flags_dead_in`: reuses the precomputed
    /// direct-call entry-read mask (`DirectSite::reads_in`, matching `flags_rw`) at direct native
    /// call sites without re-reading guest code, and `flag_rw_faults` everywhere else.
    fn inst_flag_rw(&self, a: u64, i: &Inst) -> (u64, u64) {
        if matches!(i.op, Op::Call | Op::CallInd)
            && let Some(&(_, d)) = self.direct.iter().find(|(at, _)| *at == a)
        {
            return (d.reads_in, fl::ARITH);
        }
        flag_rw_faults(i, &self.cfg)
    }

    /// One guest instruction (not a threaded jump) at its boundary; returns where its code
    /// starts. In a deferred run's first pass after the accumulator took a result, the fault
    /// exits it records are the run's (defer.rs).
    fn one(&mut self, a: u64, i: &Inst, live: u64, elide: bool) -> usize {
        debug_assert!(self.fused_br.is_none() || i.op == Op::Jcc);
        self.carried = false;
        if self.cfg.maddubs_keep_wide {
            self.mb_enter(a);
        }
        if self.pool_helper.contains(&a) && (self.yc.has_dirty() || self.yc.has_mm_dirty()) {
            self.yflush();
        }
        if self.cfg.vra {
            // (i) Non-keeping flushes first (keeps paired MMX flushes intact)
            if self.cfg.ywb {
                if self.yc.has_dirty() && !avx::ywb_keeps(i, self.cfg.ycache_loop) {
                    self.yflush();
                }
            } else if self.yc.has_dirty() && !avx::keeps_dirty(i, &self.cfg) {
                self.yflush();
            }
            if self.yc.has_mm_dirty() && !self.mm_keeps(i) {
                self.mflush();
            }
            // (ii) Low-pool eviction independent of cfg.ywb and has_dirty
            self.vra_low_evict(i);
            // (iii) Dirty caps (after low eviction to avoid double spills)
            if self.cfg.ywb {
                self.ywb_begin(i);
            }
            self.mmxr_begin(i);
        } else {
            if self.cfg.ywb {
                self.ywb_begin(i);
            }
            // (Config::mmxwb: unstored MMX values go to the state before anything that may raise,
            // call out or leave)
            if self.yc.has_mm_dirty() && !self.mm_keeps(i) {
                self.mflush();
            }
            self.mmxr_begin(i);
        }
        if self.cfg.maddubs_keep_wide {
            self.mb_sync_end();
        }
        self.mm_defer = self.mmxwb_on() && (self.mm_keeps(i) || self.mmxr_entry(i));
        self.bounds.push((self.a.pos() as u32, a));
        self.insn_bound = self.bounds.len() - 1;
        self.note_state();
        if self.sm_eager.contains(&a)
            || (self.cfg.xlate_jcc
                && i.op == Op::Jcc
                && !self.steady_jcc(a, i)
                && !self.fallsb_fork_jcc(a, i)
                && !self.jcc_sink_jcc(a, i))
        {
            self.state_canon();
        }
        if self.cfg.ywb {
            self.ywb_at(i);
        }
        self.mmxr_at(i);
        self.elide = elide;
        self.riprel = i.riprel;
        if i.riprel
            && i.ops
                .iter()
                .any(|o| matches!(o, Operand::Mem(m) if m.addr32))
        {
            // EIP-relative (0x67): the address wraps at 4 GiB, no shift moves it
            self.nopic = true;
        }
        let keep_dirty = if self.cfg.ywb {
            avx::ywb_keeps(i, self.cfg.ycache_loop)
        } else {
            avx::keeps_dirty(i, &self.cfg)
        };
        if self.yc.has_dirty() && !keep_dirty {
            self.yflush();
        }
        self.ydefer = (self.cfg.avxq & AVXQ_DEFER != 0 || self.cfg.ywb)
            && keep_dirty
            && self.ymain
            && self.defer.is_none()
            && self.x87_scr.is_none();
        let p0 = self.a.pos();
        #[cfg(debug_assertions)]
        let live_before = if self.cfg.vra {
            self.yc.live_phys_mask()
        } else {
            0
        };
        #[cfg(debug_assertions)]
        {
            self.vra_guard_start = None;
        }
        let (acc, f0) = (
            self.defer.as_ref().is_some_and(|l| l.acc),
            self.faults.len(),
        );
        if !self.cfg.single_step && super::probe::at(a) {
            // VMMATE_X86_PROBE: the helper logs the guest state as it is here; its
            // call clobbers NZCV (the producer's flags are in the state: `elide`), and a single
            // step's helper slot is the stepped instruction's own (`helper_inst_body`)
            self.helper_inst(a, &super::probe::marker());
            self.nz_cur = None;
            self.mbk = None;
        }
        let join = self.xjoin.binary_search(&a).is_ok();
        if self.cfg.shuf_single && join {
            self.xeq = [XEQ_NONE; 16];
        }
        if self.cfg.lazy_fault_flags && join {
            self.gpr_alias_clear();
        }
        self.ad_carry = if join { None } else { self.ad_next.take() };
        self.ad_next = None;
        let h0_one = self.nhelpers;
        #[cfg(feature = "test-hooks")]
        if a != 0 && FORCE_POOL_EXHAUST_AT.with(|c| c.get()) == a && !self.pool_helper.contains(&a)
        {
            let (h0, m0) = self.yc.slot0_contents();
            LAST_EXHAUST_SLOT0.store(
                (h0 as u32) | ((m0 as u32) << 16),
                std::sync::atomic::Ordering::Relaxed,
            );
            self.yc.force_exhaust_for_test();
        }
        let (r, w) = self.inst_flag_rw(a, i);
        self.flags_dead_in = self.may_tear() && !super::probe::at(a) && ((live & !w) | r == 0);
        self.inst(a, i, live);
        self.flags_dead_in = false;
        if self.pool_exhausted.is_some() {
            self.ydefer = false;
            self.mm_defer = false;
            self.yc.end();
            return p0;
        }
        if self.cfg.shuf_single {
            self.xeq_note(i);
        }
        // (without Config::rdtsc_plain a call continuation starts like a block:
        // Config::call_cont)
        self.prev_fence = i.op == Op::Fence
            || (!self.cfg.rdtsc_plain
                && self.cfg.call_cont
                && matches!(i.op, Op::Call | Op::CallInd));
        self.fence_adj = i.op == Op::Fence;
        self.prev_rdtsc = i.op == Op::Rdtsc;
        if acc && let Some(l) = &mut self.defer {
            l.faults.extend(f0..self.faults.len());
        }
        // the YMM upper-half copies survive VEX code (which keeps them right itself) and the
        // integer forms that do not call out of generated code
        // (Config::mmxv: and MMX code, which keeps MMX copies there, translate/mmx.rs)
        let keeps = avx::keeps_ycache(i)
            || self.cfg.ycache_loop && avx::keeps_ycache_more(i)
            || self.cfg.mmxv && crate::interp::mmx::is_mmx(i);
        // (Config::mmxr: a run entry's helper path rejoins with the pool's copies reloaded)
        let (b0, bf0) = self.mmxr_body.take().unwrap_or((p0, f0));
        let called = avx::calls_out(&self.a.code, &self.relocs, b0 / 4);
        if self.cfg.lazy_fault_flags {
            if called || self.nhelpers != h0_one {
                self.gpr_alias_clear();
            } else {
                self.gpr_alias_note(i);
            }
        }
        #[cfg(debug_assertions)]
        {
            let (guard_start, live_guard) =
                self.vra_guard_start.take().unwrap_or((b0, live_before));
            let mmx_body_guard = i.vex == 0 && crate::interp::mmx::is_mmx(i);
            let check_called = avx::calls_out(&self.a.code, &self.relocs, guard_start / 4);
            if self.cfg.vra
                && self.pool_exhausted.is_none()
                && (i.vex != 0 || ((keeps || mmx_body_guard) && !check_called))
            {
                let handed = self.yc.handed_out_phys_mask();
                let low_guard = if self.yc.is_low_blocked() {
                    0
                } else {
                    0x3fu32 << 18
                };
                let forbid = (live_guard | low_guard) & !handed;
                if forbid != 0 {
                    // Invariant: inline cold helper paths sit at instruction end (via `escape` /
                    // `slow_tail`); `MMX` entry prologues are skipped via `vra_guard_start`.
                    // Continue past `fpcr` calls and `B` relocs; stop only at non-`fpcr` `BL`
                    // calls (which clobber caller-saved regs and may be followed by `escape`
                    // reloads) or `BR`/`RET` exits.
                    for (wi, &w) in self.a.code.iter().enumerate().skip(guard_start / 4) {
                        let off = (wi * 4) as u32;
                        if let Some(&(_, is_call, to)) = self.relocs.iter().find(|r| r.0 == off) {
                            if to == self.stubs.fpcr || !is_call {
                                continue;
                            }
                            break;
                        }
                        let fx = super::statemap::effects(w);
                        if fx.call || fx.exit {
                            break;
                        }
                        let hit = fx.v & forbid;
                        assert_eq!(
                            hit,
                            0,
                            "VRA debug guard: {:?} (vex={}) at {a:#x} word {wi} ({w:#010x}) \
                             clobbered live/low pool regs {hit:#010x} (live={live_guard:#010x}, \
                             handed={handed:#010x}, low_blocked={})",
                            i.op,
                            i.vex,
                            self.yc.is_low_blocked()
                        );
                    }
                }
            }
        }
        if self.mmxr_on() && (called || self.faults.len() > bf0) {
            self.mmxr_called_out();
        }
        if i.vex == 0 && (!keeps || called) {
            if self.cfg.ywb {
                self.ywb_called_out();
            }
            self.yc.forget();
        }
        if self.cfg.maddubs_keep_wide {
            self.mb_step(a + i.len as u64, i, called);
        }
        self.ydefer = false;
        self.mm_defer = false;
        self.yc.end();
        p0
    }

    /// [`super::MUTATE`]: the words of the instruction at host bytes `[p0, p1)` that are
    /// neither relocated nor patched later, and the one mutation asked for.
    #[cold]
    fn mutate(&mut self, p0: usize, p1: usize, m: u64) {
        let fixed = |o: u32| {
            self.relocs.iter().any(|r| r.0 == o)
                || self.out_slots.iter().any(|r| r.0 == o)
                || self.out_ics.iter().any(|r| r.0 == o)
                || self.hrelocs.iter().any(|r| (r.0..r.0 + 16).contains(&o))
        };
        // the instruction's inline code, then its x87 tails (translate/x87.rs)
        let tails = self
            .x87_spans
            .iter()
            .filter(|&&(start, ..)| (p0..p1).contains(&start))
            .flat_map(|&(_, a, b)| a / 4..b / 4);
        let words: Vec<(u32, u32)> = (p0 / 4..p1 / 4)
            .chain(tails)
            .filter(|&w| !fixed(w as u32 * 4))
            .map(|w| (w as u32, self.a.code[w]))
            .collect();
        if m & super::MUTATE_MEASURE == 0
            && let Some(&(w, v)) = words.get((m as u32 as usize).wrapping_sub(1))
            && let Some(v) = super::mutate_word(v, (m >> 32) as u32 & 0xff)
        {
            self.a.code[w as usize] = v;
        }
        *super::MUTATE_WORDS
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = words;
        super::MUTATE_RECORDS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    /// `Config::given_up_checks`: compare the guest bytes of `insts` (address, length, the bytes
    /// decoded) with memory, 8, 4, 2 and 1 bytes at a time along each run of adjacent
    /// instructions; any difference branches to the stale exit ([`Tr::finish`]). x16 and x17
    /// only, and no flags (EOR, CBNZ): the guest's state at the entry is untouched. About ten
    /// host instructions per 8 guest bytes.
    fn byte_check(&mut self, insts: &[(u64, u8, [u8; 16])]) {
        let mut runs: Vec<(u64, Vec<u8>)> = Vec::new();
        let mut sorted: Vec<&(u64, u8, [u8; 16])> = insts.iter().collect();
        sorted.sort_unstable_by_key(|r| r.0);
        for &&(a, n, b) in &sorted {
            let b = &b[..n as usize];
            match runs.last_mut() {
                Some((s, v)) if *s + v.len() as u64 >= a => {
                    // adjacent (or overlapping: one decode of the same bytes)
                    let skip = (*s + v.len() as u64 - a) as usize;
                    if skip < b.len() {
                        v.extend_from_slice(&b[skip..]);
                    }
                }
                _ => runs.push((a, b.to_vec())),
            }
        }
        for (a, v) in runs {
            let mut k = 0;
            while k < v.len() {
                let n = match v.len() - k {
                    8.. => 8,
                    4..=7 => 4,
                    2 | 3 => 2,
                    _ => 1,
                };
                let mut w = [0u8; 8];
                w[..n].copy_from_slice(&v[k..k + n]);
                let sf = n == 8;
                self.guest_imm(X16, a + k as u64);
                self.a.ldr_uoff(n as u8, X16, X16, 0);
                self.a.mov_imm(sf, X17, u64::from_le_bytes(w));
                self.a.eor_lsr(sf, X16, X16, X17, 0);
                let p = self.a.cbz_fwd(sf, true, X16);
                self.stale.push(p);
                k += n;
            }
        }
    }

    /// Where a back edge to this block's entry branches: the entry, or with a loop head
    /// (`Config::ycache_loop`) the head, after the copies it assumes are put in their
    /// registers. Records the copies held here, and the target as the block's loop head
    /// (`Out::loop_head`).
    fn loop_back(&mut self) -> usize {
        self.state_canon();
        let to = self.loop_back_to();
        self.loop_head = Some(to);
        to
    }

    /// [`Tr::loop_back`]'s target.
    fn loop_back_to(&mut self) -> usize {
        self.loops = true;
        if !self.cfg.ycache_loop {
            return self.warm_target();
        }
        // (a helper call in this instruction's condition clobbered the pool; from the
        // instruction's start, not from a state point inside it)
        let p0 = self
            .bounds
            .get(self.insn_bound)
            .map_or(0, |b| b.0 as usize / 4);
        if avx::calls_out(&self.a.code, &self.relocs, p0) {
            self.yc.forget();
        }
        self.yc_back = Some(self.yc);
        match self.yc_head {
            Some((h, head, _)) => {
                self.ycache_reconcile(&h);
                head
            }
            None => self.warm_target(),
        }
    }

    /// `Config::loop_steady`: is `i` at `a` the back edge [`Tr::steady_edge`] translates (with
    /// the record as it is: no XPERF-XLATECUT canonical start)?
    fn steady_jcc(&self, a: u64, i: &Inst) -> bool {
        self.steady
            && i.op == Op::Jcc
            && self.at_end(a)
            && i.target == self.start
            && !self.cfg.single_step
            && !self.jit.t2_head(self.start)
    }

    /// `Config::fallsb_f2`: is `i` at `a` a Jcc a superblock went on past (not its last
    /// instruction, its taken side through its own slot: [`Tr::fallsb_fork`]), translated with
    /// the record as it is (no XPERF-XLATECUT canonical start)? Its taken exit writes the record
    /// (`Tr::f2_exit`, then the slot and NZCV-CARRIER's edge), the fall-through keeps it pending.
    fn fallsb_fork_jcc(&self, a: u64, i: &Inst) -> bool {
        self.fallsb_fork
            && i.op == Op::Jcc
            && self.cfg.nzcv_into_jcc
            && !self.at_end(a)
            && i.target != self.start
            && !(self.cfg.x87_zone_links && self.x87z)
    }

    /// Cached `live_in(next, 2) != 0` for a Jcc at `a` (reuses backward liveness at block end).
    fn jcc_fall_live(&mut self, a: u64, next: u64) -> bool {
        if self.rg.is_none() && a == self.last_addr {
            *self
                .jcc_end_fall
                .get_or_insert_with(|| self.jit.live_in(next, 2) != 0)
        } else {
            self.jit.live_in(next, 2) != 0
        }
    }

    /// Cached `live_in(target, 2) != 0` for a Jcc at `a` (reuses backward liveness at block end).
    fn jcc_taken_live(&mut self, a: u64, target: u64) -> bool {
        if self.rg.is_none() && a == self.last_addr {
            *self
                .jcc_end_taken
                .get_or_insert_with(|| self.jit.live_in(target, 2) != 0)
        } else {
            self.jit.live_in(target, 2) != 0
        }
    }

    /// `Config::jcc_sink`: is `i` at `a` a block-ending Jcc (outside regions, x87 zones, self-loops
    /// and NZCV-CARRIER) with a pending FLAGS2 record where at most one edge reads flags? Exempt
    /// from [`Config::xlate_jcc`]'s up-front canonicalisation so the record is sunk to the edge
    /// that reads it alone.
    fn jcc_sink_jcc(&mut self, a: u64, i: &Inst) -> bool {
        self.cfg.jcc_sink
            && !self.carrier
            && self.f2.is_some()
            && i.op == Op::Jcc
            && self.at_end(a)
            && self.rg.is_none()
            && !(self.cfg.x87_zone_links && self.x87z)
            && !(i.target == self.start && !self.cfg.single_step && !self.jit.t2_head(self.start))
            && !self.yc.has_dirty()
            && !self.yc.has_mm_dirty()
            && (!self.jcc_fall_live(a, a + i.len as u64) || !self.jcc_taken_live(a, i.target))
    }

    /// `Config::rmw_pend`: if an earlier `rmw_pend` instruction in this block placed guest data
    /// into `FOP` (`self.fop_stale`) and no subsequent instruction on this path has overwritten
    /// `FOP` with a valid lazy-flag op, reset `FOP` to `MATERIALIZED` (`0`) and clear
    /// `self.fop_stale`.
    ///
    /// Contract (also called by B3 region exits and dead edges):
    /// - Caller must not have a live `FOP`-naming `self.f2` record still needed on this path
    ///   (either `self.f2` is `None`, or it has been dropped/taken for this dead edge, or
    ///   replaced by a non-`FOP`-naming record).
    /// - Preserves host `NZCV` and all guest/scratch registers (`movz x13, #0` only).
    /// - Emits 0 words on clean-`FOP` blocks (`!self.fop_stale`).
    /// - Clears `self.fop_stale = false` on the current path; callers emitting a side-branch
    ///   arm before returning to the continuing path must save and restore `self.fop_stale`.
    pub(super) fn fop_clear_if_dirty(&mut self) {
        if self.fop_stale {
            let k = self.a.tag(cause::FLAGS);
            self.a.movz(true, FOP, MATERIALIZED as u32, 0);
            self.a.untag(k);
            self.fop_stale = false;
        }
    }

    /// Dead edge of a `jcc_sink` one-live branch: caller already proved the edge dead via
    /// `jcc_fall_live`/`jcc_taken_live`, so delegate to [`Tr::f2_exit_dead`] without repeating
    /// `Jit::live_in`.
    fn jcc_sink_dead(&mut self, p2: Option<flags2::Pend>) {
        self.f2_exit_dead(p2);
    }

    /// `Config::loop_steady`: the steady copy's head, before its first instruction: the first
    /// body's back edge lands here, and the copy is translated from the state it left (the
    /// record pending, the MMX run's state), all else canonical. False: that back edge left no
    /// record pending, so there is no copy.
    fn steady_begin(&mut self) -> bool {
        let Some(s) = self.steady_in else {
            return false;
        };
        let here = self.a.pos();
        self.a.fix_bcond(s.bc, here);
        self.steady_head = Some(here);
        self.loop_head = Some(here);
        self.f2 = Some(s.pend);
        self.fop_stale = s.fop_stale;
        self.bounds.push((here as u32, self.start));
        self.f2_nz = None;
        (self.mmx_run, self.mmx_se) = s.mmx;
        self.known = None;
        self.nzcv_live_from = None;
        self.nzcv = None;
        self.nz_cur = None;
        self.exit_known = None;
        self.carried = false;
        self.nz_back = None;
        self.hi_zero = 0;
        // (Config::mmx_loop: the MMX copies both back edges into the head put in place)
        self.yc = self
            .steady_mm
            .unwrap_or_else(|| avx::YCache::new(self.cfg.vra));
        self.prev_fence = !self.cfg.rdtsc_plain;
        self.fence_adj = false;
        self.prev_rdtsc = false;
        self.mem_hint = None;
        self.mbk = None;
        self.lane_a = None;
        self.xeq = [XEQ_NONE; 16];
        self.gpr_alias_clear();
        self.note_state();
        true
    }

    /// `Config::loop_steady` with `Config::mmx_loop`: at a back edge into the steady copy's
    /// head (the values stored), the copies the head assumes put in their registers. A helper
    /// call in the edge's condition clobbered the pool: from the state then.
    fn steady_mm_place(&mut self) {
        if !self.cfg.mmx_loop {
            return;
        }
        let p0 = self
            .bounds
            .get(self.insn_bound)
            .map_or(0, |b| b.0 as usize / 4);
        if avx::calls_out(&self.a.code, &self.relocs, p0) {
            self.yc.forget();
        }
        if self.steady_head.is_some() {
            self.steady_back = Some(self.yc);
        }
        if let Some(h) = self.steady_mm {
            self.mm_reconcile(&h);
        }
    }

    /// Snapshot the translator state at a Jcc fork (`Taken::Path`) for the out-of-line path.
    pub(super) fn path_state(&self) -> PathState {
        PathState {
            known: self.known,
            nzcv: self.nzcv,
            hi_zero: self.hi_zero,
            yc: self.yc,
            prev_fence: self.prev_fence,
            f2: self.f2,
            fop_stale: self.fop_stale,
        }
    }

    /// Restore a fork's [`PathState`] at `Head::Path` (clearing intra-segment transient state).
    pub(super) fn set_path_state(&mut self, st: PathState) {
        self.known = st.known;
        self.nzcv = st.nzcv;
        self.hi_zero = st.hi_zero;
        self.yc = st.yc;
        self.prev_fence = st.prev_fence;
        self.f2 = st.f2;
        self.fop_stale = st.fop_stale;
        self.f2_nz = None;
        self.fence_adj = false;
        self.prev_rdtsc = false;
        self.mem_hint = None;
        self.ad_next = None;
        self.mbk = None;
        self.lane_a = None;
    }
    /// `Config::loop_steady`: a self-loop block's back edge (its last instruction, a Jcc to the
    /// entry). The upper halves and MMX values are stored first (the copy's head assumes no
    /// pool copy; with `Config::mmx_loop` the MMX copies its own back edge held, both edges
    /// into it putting them in their registers: [`Tr::steady_mm_place`]), then the condition:
    /// - the first body's, with a record pending: taken into the steady copy, which follows;
    /// - the copy's, ending in the state it began in: taken to the copy's head, after the
    ///   suspend check (`CpuState::pending`), whose cold stub leaves the way the next case does;
    /// - otherwise (no record pending; the copy ending in another state, which drops it): taken
    ///   to the entry with the record written (in the carrier when the entry saves it), as the
    ///   back edge without a copy.
    ///
    /// The fall-through leaves for `next` with the record written only when it reads a flag.
    fn steady_edge(&mut self, addr: u64, i: &Inst, next: u64) {
        let nz_at = self.a.code.len();
        self.yflush();
        if self.yc.has_mm_dirty() {
            self.mflush();
        }
        // (NZCV-CARRIER: before cond() consumes nz_cur; its filter guarantees cond emits nothing)
        let held = self.exit_held().filter(|&k| nz_map(k, i.cc >> 1).is_some());
        let pend = self.f2.is_some();
        let c = self.cond(i.cc);
        let held = held.filter(|_| !pend || self.f2_still_held());
        self.loops = true;
        let mmx = (self.mmx_run, self.mmx_se);
        let keep = (
            self.f2,
            self.fop_stale,
            self.known,
            self.nzcv,
            self.nz_cur,
            self.carried,
            self.exit_known,
        );
        let ends = |s: &Steady| keep.0 == Some(s.pend) && mmx == s.mmx && (!keep.1 || s.fop_stale);
        match (self.steady_head, keep.0) {
            (None, Some(pend)) => {
                // (Config::ycache_loop: the pool's copies here, so a loop head that would hold
                // YMM copies is found and translated without the copy)
                self.loop_back_to();
                self.steady_mm_place();
                let bc = self.a.bcond_fwd(c);
                self.steady_in = Some(Steady {
                    pend,
                    fop_stale: keep.1,
                    mmx,
                    bc,
                });
                let p2 = self.f2.take();
                self.f2_exit(p2, next);
                // (loop_back_to emits only vmov/vldr; bcond_fwd and f2_exit leave NZCV alone)
                self.edge_held = held;
                self.slot(next);
                self.edge_held = None;
            }
            (Some(head), Some(_)) if self.steady_in.as_ref().is_some_and(ends) => {
                self.steady_mm_place();
                let arm_held = held.filter(|_| self.f2_nz_holds(nz_at));
                self.a.ldr_uoff(1, X16, ST, crate::state::off::PENDING);
                let stub = self.a.cbz_fwd(false, true, X16);
                let from = self.a.pos();
                self.a.bcond(c, from, head);
                let exit = self.a.pos();
                let p2 = self.f2.take();
                self.f2_exit(p2, next);
                // (both paths into exit run only ldrb/cbnz/bcond/f2_exit, leaving NZCV alone)
                self.edge_held = held;
                self.slot(next);
                self.edge_held = None;
                let here = self.a.pos();
                self.a.fix_bcond(stub, here);
                (
                    self.f2,
                    self.fop_stale,
                    self.known,
                    self.nzcv,
                    self.nz_cur,
                    self.carried,
                    self.exit_known,
                ) = keep;
                self.bounds.push((here as u32, addr));
                self.note_state();
                let from = self.a.pos();
                self.a.bcond(c.invert(), from, exit);
                self.steady_entry(arm_held);
            }
            _ => {
                if self.steady_head.is_some() {
                    self.steady_failed = true;
                }
                self.loop_head = Some(0);
                let skip = self.a.bcond_fwd(c.invert());
                self.steady_entry(held);
                let here = self.a.pos();
                self.a.fix_bcond(skip, here);
                (
                    self.f2,
                    self.fop_stale,
                    self.known,
                    self.nzcv,
                    self.nz_cur,
                    self.carried,
                    self.exit_known,
                ) = keep;
                self.bounds.push((here as u32, addr));
                self.note_state();
                let p2 = self.f2.take();
                self.f2_exit(p2, next);
                // (fall path jumps over steady_entry with bcond; f2_exit leaves NZCV alone)
                self.edge_held = held;
                self.slot(next);
                self.edge_held = None;
            }
        }
    }

    /// `Config::loop_steady`: from a back edge's taken path to the entry (offset 0, its safe
    /// point), the flags in the form the entry takes them: the carrier when the entry saves it,
    /// else the record (written when the entry reads a flag).
    fn steady_entry(&mut self, held: Option<u64>) {
        if self.carrier && self.entry_live {
            self.f2_nz = None;
            self.carrier_out(held.filter(|_| self.known.is_some() || self.f2.is_some()));
        } else if self.jit.live_in(self.start, 2) != 0 {
            self.f2_canon();
        } else {
            self.f2 = None;
            self.fop_clear_if_dirty();
        }
        self.state_canon();
        let from = self.a.pos();
        self.a.b(from, 0);
    }

    /// The instruction at `addr` is the block's last, or in a region its path's last.
    fn at_end(&self, addr: u64) -> bool {
        match self.rg {
            Some(r) => r.last,
            None => addr == self.last_addr,
        }
    }

    /// `B abs` (a stub: outside the block, relocated when the block is placed).
    fn b_to(&mut self, abs: usize) {
        debug_assert!(
            !(self.carried && abs == self.stubs.exit),
            "NZCV-CARRIER: an exit into Rust with the flags in the carrier (Tr::exit_into_rust)"
        );
        self.ywb_check_out();
        reloc(&mut self.a, &mut self.relocs, false, abs);
    }
    /// `BL abs` (as [`Tr::b_to`]).
    fn bl_to(&mut self, abs: usize) {
        self.ywb_check_out();
        reloc(&mut self.a, &mut self.relocs, true, abs);
    }
    /// `Config::ywb`: code leaving generated code finds every upper half stored, else the
    /// block goes again without YWB.
    fn ywb_check_out(&mut self) {
        if self.cfg.ywb && self.yc.has_dirty() {
            self.ywb_failed = true;
        }
        if self.cfg.mmxr && self.yc.has_mm_dirty() {
            self.mmxr_failed = true;
        }
    }
    /// Whether generated code may leave a torn lazy-flag record (`FOP/FRES/FS1/FS2`) or
    /// uninitialized carrier on statically dead paths ([`Config::may_tear`]).
    pub(super) fn may_tear(&self) -> bool {
        self.cfg.may_tear()
    }

    /// A patchable direct jump to guest `target` (initially to a stub that exits for linking).
    /// `bc`: optional byte offset of a `B.cond` instruction intended to target this slot directly.
    fn slot_body(&mut self, target: u64, bc: Option<usize>) {
        self.state_canon();
        let was = self.carried;
        self.carrier_edge(target);
        assert!(
            !self.yc.has_dirty(),
            "a link slot with unstored upper halves"
        );
        assert!(
            !self.yc.has_mm_dirty(),
            "a link slot with unstored MMX values"
        );
        if let Some(r) = self.nz_back {
            self.a.msr_nzcv(r);
        }
        // (Config::x87_neon: a Jcc inside an x87 run's pass: its taken path writes the x87 state
        // and leaves the zone in a cold stub, which comes back to the slot)
        if let Some(x) = self.x87_xit.take() {
            let p = self.a.pos();
            self.a.e(0x1400_0000);
            self.x87_xits.push((p, x));
        }
        let p = self.a.pos();
        self.a.e(0);
        self.slots.push((p, target, false));
        if let Some(bc) = bc
            && a64::bcond_retarget(self.a.code[bc / 4], bc, p, p).is_some()
        {
            self.bcond_slots.push((p as u32, bc as u32));
        }
        if self.carried {
            self.slots_c.push(p);
        }
        self.carried = was;
    }

    /// [`Tr::slot_body`] under cause link (x86-emulator.md 10.46).
    fn slot(&mut self, target: u64) {
        let k = self.a.tag(cause::LINK);
        self.slot_body(target, None);
        self.a.untag(k);
    }

    /// [`Tr::slot`] for a conditional exit whose `B.cond` at byte offset `bc` branches directly
    /// to this slot (recorded for `Config::bcond_exact` retargeting in `Jit::patch_slot`).
    fn slot_bcond(&mut self, target: u64, bc: usize) {
        let k = self.a.tag(cause::LINK);
        self.slot_body(target, Some(bc));
        self.a.untag(k);
    }

    /// The indirect stub's table lookup for guest target x16, inline (6 instructions): T1 =
    /// the host code on a hit; returns the position of the B.NE taken on a miss (always for
    /// x16 = 0: `data::TABLE`'s empty keys).
    fn table_probe_body(&mut self) -> usize {
        if self.cfg.count_ind {
            super::ic::count(&mut self.a, &super::ic::PROBES);
        }
        table_probe_words(&mut self.a, self.carrier)
    }

    /// docs/designs/x64-heap-binding.md: the import call through `d` binds to
    /// vmmate-heap's leaf for HeapAlloc or HeapFree ([`X64HeapSite`]): x64 code with
    /// `Config::x64_heap` and inline ARM64EC calls, through a plain `[rip+disp]` or `[abs]`
    /// slot, or a register (`call r12`: an import's address hoisted out of a loop) whose value
    /// at the block's entry predicts it, that holds ntdll's RtlAllocateHeap or RtlFreeHeap now
    /// (or a module's import thunk to it), and the host's descriptor enabled. Only the
    /// prediction: [`Tr::x64_heap_site`] compares the target again on every call.
    fn x64_heap_kind(&mut self, d: &Operand) -> Option<X64HeapSite> {
        if !self.x64_heap_on() {
            return None;
        }
        let t = match *d {
            Operand::Mem(m) => {
                if m.base != NO_REG
                    || m.index != NO_REG
                    || m.seg != Seg::None
                    || m.size != 8
                    || m.addr32
                {
                    return None;
                }
                u64::from_le_bytes(super::xcopy::read::<8>(m.disp as u64)?)
            }
            Operand::Gpr { num, size: 8 } => self.jit.pred_gpr64?[num as usize & 15],
            _ => return None,
        };
        self.x64_heap_target(t)
    }

    /// [`Tr::x64_heap_kind`]'s mode gates: x64 code with inline ARM64EC calls and
    /// `Config::x64_heap`, not a single step (debug registers and the trap flag run there) and
    /// no probes (they count or trace every guest call).
    fn x64_heap_on(&self) -> bool {
        !self.cfg.bits32
            && self.cfg.inline_ec
            && self.cfg.x64_heap
            && !self.cfg.single_step
            && !super::probe::any()
    }

    /// Record an x64-heap watched entry address in `self.deps` and its 24-byte `[-8, +16)`
    /// snapshot in `self.x64_heap_hashed` (deduplicated) so `Jit::publish` protects its page,
    /// rehashes it after protection, and drops/revives this block on writes to that page.
    fn x64_heap_note_dep(&mut self, addr: u64, bytes: [u8; super::native::X64_HEAP_WIN]) {
        if addr == 0 {
            return;
        }
        if !self.deps.contains(&addr) {
            self.deps.push(addr);
        }
        let lo = addr - super::native::X64_HEAP_PRE;
        if !self.x64_heap_hashed.iter().any(|&(a, _)| a == lo) {
            self.x64_heap_hashed.push((lo, bytes));
        }
    }

    /// The binding for a call to `t`: the HeapAlloc or HeapFree export itself, or an import
    /// thunk (`jmp [rip+x]`, kernel32's own HeapFree) whose slot holds it now; the first such
    /// thunk of each kind is learned process-wide (the table's thunk words), a different one
    /// later does not bind. Verifies pre-bind entry/thunk bytes and arms the live guard slot
    /// only after SMC-protecting and re-verifying the watched pages (N1 inline-hook safety).
    fn x64_heap_target(&mut self, t: u64) -> Option<X64HeapSite> {
        use super::native as n;
        use std::sync::atomic::Ordering::Relaxed;
        let h = n::X64_HEAP.get().copied()?;
        let kind = |v: u64| {
            if v == h.alloc_ec {
                Some(true)
            } else if v == h.free_ec {
                Some(false)
            } else {
                None
            }
        };
        let (site, thunk_dep) = match kind(t) {
            Some(alloc) => {
                if !self.jit.x64_heap_slots() || !self.jit.x64_heap_arm_export(alloc) {
                    return None;
                }
                (
                    X64HeapSite {
                        alloc,
                        thunk: false,
                    },
                    None,
                )
            }
            None => {
                let win = n::read_x64_heap_window(t)?;
                let b = &win[n::X64_HEAP_PRE as usize..];
                if b[..2] != [0xff, 0x25] {
                    return None;
                }
                let slot = t
                    .wrapping_add(6)
                    .wrapping_add(i32::from_le_bytes([b[2], b[3], b[4], b[5]]) as i64 as u64);
                let alloc = kind(u64::from_le_bytes(super::xcopy::read::<8>(slot)?))?;
                if !self.jit.x64_heap_slots()
                    || !self.jit.x64_heap_arm_export(alloc)
                    || !self.jit.x64_heap_arm_thunk(alloc, t, slot, win)
                {
                    return None;
                }
                (X64HeapSite { alloc, thunk: true }, Some((t, win)))
            }
        };
        let w = h.watch(site.alloc);
        self.x64_heap_note_dep(w.addr, w.bytes);
        if w.ffwd_addr != 0 {
            self.x64_heap_note_dep(w.ffwd_addr, w.ffwd_bytes);
        }
        if let Some((ta, tw)) = thunk_dep {
            self.x64_heap_note_dep(ta, tw);
        }
        n::X64_HEAP_SITES.fetch_add(1, Relaxed);
        Some(site)
    }

    /// An import call to HeapAlloc or HeapFree ([`Tr::x64_heap_kind`]), X16 its target
    /// and the return address (T0) pushed, the state canonical and the flags where the call
    /// leaves them. While X16 is the bound export (or, for a thunk site, the learned thunk
    /// while its slot holds the export), vmmate-heap's leaf runs first (contract:
    /// crates/vmmate-heap/src/tcache/x64.rs; x0-x2 are RCX, RDX and R8 in the GP map, x17 the
    /// TEB's thread-cache slot): a hit is the whole call (the return address popped again,
    /// RAX the result, R9-R11 volatile, nothing else of the guest changed) and leaves for the
    /// next instruction; a miss leaves every guest register as it was, and the ordinary call
    /// follows with X16 and T0 restored. Host NZCV (the carrier's flags, or a producer's) is
    /// kept on the host stack around the leaf. A hit never clears "emulating": a suspension
    /// that arrives meanwhile waits for the next block's entry, as in straight-line code. It
    /// leaves the dead word below RSP written, as the call did.
    fn x64_heap_site(&mut self, site: X64HeapSite, next: u64, s: u8) {
        use super::native as n;
        let (ec, ec_orig, leaf, thunk, thunk_orig, tslot) = if site.alloc {
            (
                n::X64_HEAP_ALLOC_EC,
                n::X64_HEAP_ALLOC_EC_ORIG,
                n::X64_HEAP_ALLOC_LEAF,
                n::X64_HEAP_ALLOC_THUNK,
                n::X64_HEAP_ALLOC_THUNK_ORIG,
                n::X64_HEAP_ALLOC_THUNK_SLOT,
            )
        } else {
            (
                n::X64_HEAP_FREE_EC,
                n::X64_HEAP_FREE_EC_ORIG,
                n::X64_HEAP_FREE_LEAF,
                n::X64_HEAP_FREE_THUNK,
                n::X64_HEAP_FREE_THUNK_ORIG,
                n::X64_HEAP_FREE_THUNK_SLOT,
            )
        };
        let table = super::HostSlot::X64_HEAP.off();
        let k = self.a.tag(cause::NATIVE);
        self.a.ldr_uoff(8, X17, TBL, table);
        let mut others = Vec::new();
        if site.thunk {
            // (T1 is free here: the ring push sets it again)
            self.a.ldr_uoff(8, T1, X17, thunk);
            self.a.eor(true, T1, T1, X16);
            others.push(self.a.cbz_fwd(true, true, T1));
            self.a.ldr_uoff(8, T1, X17, tslot);
            self.a.ldr_uoff(8, T1, T1, 0);
            self.a.ldr_uoff(8, X17, X17, ec);
            self.a.eor(true, X17, X17, T1);
        } else {
            self.a.ldr_uoff(8, X17, X17, ec);
            self.a.eor(true, X17, X17, X16);
        }
        others.push(self.a.cbz_fwd(true, true, X17));
        // (T0 and T1 are free from here: a miss sets T0 again)
        self.a.mrs_nzcv(T1);
        self.a.str_pre_sized(8, T1, a64::SP, -16);
        self.a.ldr_uoff(8, X16, TBL, table);
        self.a.ldr_uoff(8, X17, X16, n::X64_HEAP_TEB);
        self.a.ldr_uoff(8, T0, ST, off::GS_BASE);
        self.a.ldr_reg(8, X17, T0, X17, false);
        self.a.ldr_uoff(8, X16, X16, leaf);
        self.a.blr(X16);
        self.a.ldr_post_sized(8, X16, a64::SP, 16);
        self.a.msr_nzcv(X16);
        let miss = self.a.cbz_fwd(true, false, T1);
        if self.cfg.count_ind {
            super::ic::count(&mut self.a, &super::native::X64_HEAP_HITS);
        }
        self.a.add_imm(true, RSP_, RSP_, u32::from(s));
        self.a.mov(true, super::GP[0], T0);
        self.slot(next);
        let here = self.a.pos();
        self.a.fix_bcond(miss, here);
        if self.cfg.count_ind {
            super::ic::count(&mut self.a, &super::native::X64_HEAP_MISSES);
        }
        // Restore X16 from the immutable *_ORIG slot (never zeroed on inline-hook disarm).
        self.a.ldr_uoff(8, X16, TBL, table);
        self.a
            .ldr_uoff(8, X16, X16, if site.thunk { thunk_orig } else { ec_orig });
        self.ret_addr(next);
        let here = self.a.pos();
        for o in others {
            self.a.fix_bcond(o, here);
        }
        self.a.untag(k);
    }

    /// Words of [`Tr::table_probe`] (a ring entry's continuation follows the BLR after it).
    fn probe_words(&self) -> i64 {
        TABLE_PROBE_WORDS
            + if self.cfg.count_ind {
                super::ic::COUNT_WORDS as i64
            } else {
                0
            }
    }

    /// [`Tr::table_probe_body`] under cause indirect (x86-emulator.md 10.46).
    fn table_probe(&mut self) -> usize {
        let k = self.a.tag(cause::INDIRECT);
        let r = self.table_probe_body();
        self.a.untag(k);
        r
    }

    /// Like [`Tr::slot`] but a BL (a guest call: the host return stack predicts its RET).
    fn call_slot_body(&mut self, target: u64) {
        self.state_canon();
        // (NZCV-CARRIER: the caller converted before its ring push, whose continuation
        // address counts the words up to the BL)
        debug_assert!(
            !self.carrier || self.carried || self.jit.live_in(target, 2) == 0,
            "NZCV-CARRIER: a call slot without the carrier"
        );
        assert!(
            !self.yc.has_dirty(),
            "a call slot with unstored upper halves"
        );
        assert!(
            !self.yc.has_mm_dirty(),
            "a call slot with unstored MMX values"
        );
        let p = self.a.pos();
        self.a.e(0);
        self.slots.push((p, target, true));
        if self.carried {
            self.slots_c.push(p);
        }
    }

    /// [`Tr::call_slot_body`] under cause link (x86-emulator.md 10.46).
    fn call_slot(&mut self, target: u64) {
        let k = self.a.tag(cause::LINK);
        self.call_slot_body(target);
        self.a.untag(k);
    }

    /// An inline cache's compare (jit/ic.rs): x17 = its literal (an LDR placed at the block's
    /// end), compared with the guest target in x16; returns the LDR's and the miss B.NE's
    /// positions. T0 and x16 are kept.
    fn ic_check(&mut self) -> (usize, usize) {
        let k = self.a.tag(cause::INDIRECT);
        let ldr = self.a.pos();
        self.a.e(LDR_LIT_X17);
        let miss = if self.carrier {
            self.a.eor(true, X17, X17, X16);
            self.a.cbz_fwd(true, true, X17)
        } else {
            self.a.cmp(true, X17, X16);
            self.a.bcond_fwd(Cond::Ne)
        };
        if self.cfg.count_ind {
            super::ic::count(&mut self.a, &super::ic::HITS);
        }
        self.a.untag(k);
        (ldr, miss)
    }

    /// An inline cache's link slot (a BL for a call), branching to its link request until
    /// `Jit::ic_fill` links it ([`Tr::finish`]).
    fn ic_slot(&mut self, bl: bool) -> usize {
        let k = self.a.tag(cause::LINK);
        let p = self.a.pos();
        self.a.e(if bl { 0x9400_0000 } else { 0x1400_0000 });
        self.a.untag(k);
        p
    }

    /// The out-of-line code of the inline caches (`Tr::ics`): each miss path, the slot's link
    /// request, and the literals after them (8-byte aligned, before the runs' table).
    fn ic_tails(&mut self) {
        let mut lits: Vec<(usize, usize, Option<usize>)> = Vec::new();
        let trim = self.cfg.ic_miss_trim;
        for ic in std::mem::take(&mut self.ics) {
            self.a.tag_class(cause::INDIRECT, class::NONE);
            let here = self.a.pos();
            self.a.fix_bcond(ic.miss, here);
            // the miss: the site's own table probe and indirect branch, as without the cache;
            // an empty literal asks for the fill once the probe found the target. Under
            // `Config::ic_miss_trim`, emit a single `b chk` right before `go`
            // (patched to `NOP` on fill or OFF: B -> NOP is ARM ARM B2.2.5-safe) instead of
            // `ldr x17, [pc, #lit]; tbnz x17, #63, chk`.
            let ldr2;
            let fill;
            let skip;
            let go;
            match ic.join {
                Some(join) => {
                    self.ring_push(self.probe_words() + if trim { 1 } else { 2 });
                    let pm = self.table_probe();
                    if trim {
                        ldr2 = None;
                        fill = 0;
                        skip = self.a.pos();
                        self.a.e(0);
                    } else {
                        ldr2 = Some(self.a.pos());
                        self.a.e(LDR_LIT_X17);
                        fill = self.a.tbz_fwd(true, X17, 63);
                        skip = 0;
                    }
                    go = self.a.pos();
                    self.a.blr(T1);
                    let back = self.a.pos();
                    let from = self.a.pos();
                    self.a.b(from, join);
                    self.ind_miss.push((pm, back));
                }
                None => {
                    let pm = self.table_probe();
                    if trim {
                        ldr2 = None;
                        fill = 0;
                        skip = self.a.pos();
                        self.a.e(0);
                    } else {
                        ldr2 = Some(self.a.pos());
                        self.a.e(LDR_LIT_X17);
                        fill = self.a.tbz_fwd(true, X17, 63);
                        skip = 0;
                    }
                    go = self.a.pos();
                    self.a.br(T1);
                    let here = self.a.pos();
                    self.a.fix_bcond(pm, here);
                    self.b_to(self.stubs.indirect);
                }
            }
            // the fill asks only for a target the table holds as a block: an ARM64EC entry
            // (host ec_call) goes on through ec_call, as without the cache (a request would
            // leave to the dispatcher on every call while the run loop skips the link of its
            // last exit, which an EC function reached before is)
            let chk = self.a.pos();
            if trim {
                self.a.patch(skip, a64::b_word(skip, chk));
                self.out_ic_skips.push((ic.slot as u32, skip as u32));
            } else {
                self.a.fix_tbz(fill, chk);
            }
            self.a.ldr_uoff(8, X17, TBL, super::HostSlot::EcCall.off());
            if self.carrier {
                // (transfer code: NZCV untouched)
                self.a.eor(true, X17, T1, X17);
                let p = self.a.cbz_fwd(true, false, X17);
                self.a.fix_bcond(p, go);
            } else {
                self.a.cmp(true, T1, X17);
                let from = self.a.pos();
                self.a.bcond(Cond::Eq, from, go);
            }
            // the slot's link request (x16 = the target), which the fill shares
            self.a.tag_class(cause::LINK, class::NONE);
            let stub = self.a.pos();
            let w = if ic.join.is_some() {
                a64::bl_word(ic.slot, stub)
            } else {
                a64::b_word(ic.slot, stub)
            };
            self.a.patch(ic.slot, w);
            let d = ic.slot as i64 - self.a.pos() as i64;
            self.a.adr(X17, d);
            self.a.orr_imm(true, X17, X17, EXIT_LINK);
            self.exit_into_rust(self.carrier);
            lits.push((ic.slot, ic.ldr, ldr2));
        }
        if lits.is_empty() {
            return;
        }
        self.a.tag_class(cause::DATA, class::NONE);
        if self.a.pos() & 7 != 0 {
            self.a.e(0);
        }
        for (slot, ldr1, ldr2) in lits {
            let at = self.a.pos();
            self.a.fix_bcond(ldr1, at);
            if let Some(p) = ldr2 {
                self.a.fix_bcond(p, at);
            }
            self.a.e(super::ic::EMPTY as u32);
            self.a.e((super::ic::EMPTY >> 32) as u32);
            self.out_ics.push((slot as u32, at as u32));
        }
    }

    /// Out-of-line miss paths for guarded monomorphic-IC inlined `CallInd` sites
    /// (`Config::ic_callinl`): emitted before `self.conts` so each miss path's
    /// continuation word (`back`) gets a drop-safe exit stub, and before `self.ind_miss` so
    /// table misses route through `stubs.indirect` with `x30 = back`.
    /// Under `NZCV-CARRIER`, `Op::CallInd` already placed the flags into the carrier (leaving
    /// `NZCV`, `FRES`, `FS1` intact across the guard), so no `carrier_out` runs here.
    fn ic_inl_tails(&mut self) {
        let misses = std::mem::take(&mut self.ic_inl_miss);
        if misses.is_empty() {
            return;
        }
        self.a.tag_class(cause::INDIRECT, class::NONE);
        for m in misses {
            debug_assert_ne!(m.join, 0, "IC-CALLINL miss without join");
            let here = self.a.pos();
            self.a.fix_bcond(m.miss, here);
            if self.cfg.count_ind {
                super::ic::count(&mut self.a, &IC_CALLINL_MISSES);
            }
            let deopt = m.deopt_slot.map(|slot| {
                // Set this thread's exact per-slot miss bit `(slot >> 5, slot & 31)` so only
                // this slot's own hits on this thread decay its leaky bucket (zero aliasing,
                // zero cross-core write traffic on monomorphic threads).
                let word_off = 4 * (slot >> 5);
                let bit = slot & 31;
                self.a.ldr_uoff(8, X17, a64::SP, super::FRAME_IC_MISS);
                self.a.ldr_uoff(4, T0, X17, word_off);
                let ok = self.a.orr_imm(false, T0, T0, 1u64 << bit);
                debug_assert!(ok);
                self.a.str_uoff(4, T0, X17, word_off);
                // Per-site leaky-bucket miss debt in `data::IC_DEOPT` (plain 32-bit load/add/store,
                // no flags touched): +16 per miss, -1 per hit down to 0, deopt once debt >= 16 * N.
                self.a
                    .e(0x9140_0000 | (super::data::IC_DEOPT >> 12) << 10 | super::TBL << 5 | X17);
                self.a.ldr_uoff(4, T0, X17, 4 * slot);
                self.a.add_imm(false, T0, T0, super::ic::DEOPT_MISS_WEIGHT);
                self.a.str_uoff(4, T0, X17, 4 * slot);
                let cap = self
                    .cfg
                    .ic_callinl_deopt
                    .saturating_mul(super::ic::DEOPT_MISS_WEIGHT)
                    .min((i32::MAX as u32) - 2 * super::ic::DEOPT_MISS_WEIGHT);
                if cap <= 4095 {
                    self.a.sub_imm(false, T0, T0, cap);
                } else {
                    self.a.mov_imm(false, T1, cap as u64);
                    self.a.sub(false, T0, T0, T1);
                }
                // Bit 31 of `(debt - cap)` is 0 iff `debt >= cap` (no flags touched).
                (self.a.tbz_fwd(false, T0, 31), slot)
            });
            self.ret_addr(m.next);
            self.ring_push(self.probe_words());
            let pm = self.table_probe();
            self.a.blr(T1);
            let back = self.a.pos();
            self.conts.push((back, m.next));
            self.a.e(a64::NOP);
            if self.carrier {
                self.carrier_save();
            }
            let from = self.a.pos();
            self.a.b(from, m.join);
            self.ind_miss.push((pm, back));
            if let Some((br, slot)) = deopt {
                let here = self.a.pos();
                self.a.fix_tbz(br, here);
                let dead = if m.flags_dead { EXIT_CODE_DEAD } else { 0 };
                self.a.mov_imm(
                    true,
                    X17,
                    ((slot as u64) << 16) | dead | (super::IC_DEOPT << 2) | EXIT_FAULT,
                );
                // Every path into `ic_inl_tails` already holds exact flags in canonical record
                // form `FOP..FS2` (`state_canon` flushed `f2`, and whenever `carrier_out` ran
                // `carrier_save` wrote `FOP = NZCV_OP, FS2 = nzcv`; when `carrier_out` was
                // skipped, hardware `NZCV` is stale and must not overwrite `FOP`/`FS2`).
                self.exit_into_rust(false);
            }
            if let (Some((br, back)), Some(slot)) = (m.hit_decay, m.deopt_slot) {
                // Out-of-line hit-side leaky-bucket decay (only entered by threads whose exact
                // per-slot bit `(slot >> 5, slot & 31)` is set): decrements `debt` by 1 down to 0,
                // then clears only this slot's own bit so future hits stay on the 3-insn fast path.
                let word_off = 4 * (slot >> 5);
                let here = self.a.pos();
                self.a.fix_tbz(br, here);
                self.a
                    .e(0x9140_0000 | (super::data::IC_DEOPT >> 12) << 10 | super::TBL << 5 | X16);
                self.a.ldr_uoff(4, X17, X16, 4 * slot);
                let clear = self.a.cbz_fwd(false, false, X17);
                self.a.sub_imm(false, X17, X17, 1);
                self.a.str_uoff(4, X17, X16, 4 * slot);
                let keep = self.a.cbz_fwd(false, true, X17);
                let at_clear = self.a.pos();
                self.a.fix_bcond(clear, at_clear);
                self.a.ldr_uoff(8, X16, a64::SP, super::FRAME_IC_MISS);
                self.a.ldr_uoff(4, X17, X16, word_off);
                let ok = self
                    .a
                    .and_imm(false, X17, X17, (!(1u32 << (slot & 31))) as u64);
                debug_assert!(ok);
                self.a.str_uoff(4, X17, X16, word_off);
                let at_ret = self.a.pos();
                self.a.fix_bcond(keep, at_ret);
                let from = self.a.pos();
                self.a.b(from, back);
            }
        }
    }

    /// Push (guest return `T0`, host continuation) on the ring; the continuation is the
    /// instruction after the BL that follows in `after_bl` instructions.
    fn ring_push_body(&mut self, after_bl: i64) {
        ring_push_words(&mut self.a, &self.cfg, after_bl);
    }

    /// Pop the ring's top entry into (T0, T1) (`Config::dispatch2`: one post-index LDP, a pop
    /// past the top reads the sentinel, which leads to the indirect stub's clamp).
    fn ring_pop(&mut self) {
        if self.cfg.count_ind {
            super::ic::count(&mut self.a, &super::ic::RING_POPS);
        }
        ring_pop_words(&mut self.a, &self.cfg);
    }

    /// Push a CALL's return address (T0, `s` bytes) on the guest stack (`Config::dispatch2`:
    /// one pre-index STR, which leaves RSP as it was when it faults).
    fn push_return(&mut self, s: u8) {
        if self.cfg.dispatch2 {
            self.a.str_pre_sized(s, T0, RSP_, -(s as i32));
            return;
        }
        self.a.stur(s, T0, RSP_, -(s as i32));
        self.a.sub_imm(true, RSP_, RSP_, s as u32);
    }

    /// A RET's pop (`d`: its imm16 operand, if any) into X16 (`Config::dispatch2`: one
    /// post-index LDR where the bytes popped fit).
    fn ret_pop(&mut self, d: Operand, s: u8) {
        let n = if let Operand::Imm(n) = d { n as u64 } else { 0 } + s as u64;
        if self.cfg.dispatch2 && n < 256 {
            self.a.ldr_post_sized(s, X16, RSP_, n as i32);
        } else {
            self.a.ldur(s, X16, RSP_, 0);
            if n < 4096 {
                self.a.add_imm(true, RSP_, RSP_, n as u32);
            } else {
                self.a.mov_imm(true, X17, n);
                self.a.add(true, RSP_, RSP_, X17);
            }
        }
    }

    /// A CALL's return address `next` in T0: Config::call_lit in 32-bit code, one LDR (literal)
    /// from a word at the block's end (Tr::finish) where MOV would take two (both 16-bit halves
    /// set and no ORR immediate); else guest_imm.
    fn ret_addr(&mut self, next: u64) {
        if self.cfg.call_lit
            && self.cfg.bits32
            && next & 0xffff != 0
            && next >> 16 != 0
            && a64::logical_imm(next, 64).is_none()
        {
            self.nopic = true;
            self.lits32.push((self.a.pos(), next as u32));
            self.a.e(0x1800_0000 | T0);
            return;
        }
        self.guest_imm(T0, next);
    }

    /// [`Tr::ring_push_body`] under cause call_ring (x86-emulator.md 10.46).
    fn ring_push(&mut self, after_bl: i64) {
        let k = self.a.tag(cause::CALL_RING);
        if self.cfg.count_ind {
            super::ic::count(&mut self.a, &super::ic::RING_PUSHES);
        }
        self.ring_push_body(after_bl);
        self.a.untag(k);
    }

    /// An out-of-line tail starts here, for the instruction whose code holds `ret` (where the
    /// tail returns): its boundary, so a float trap in the tail (FPCR.IDE, jit::fpcr_stub; NaN
    /// fixups compare every lane) restarts that instruction, not the block's last one.
    fn tail_bound(&mut self, ret: usize) {
        self.tail_bound_in(ret, self.bounds.len());
    }

    /// [`Tr::tail_bound`] over the first `n` bounds entries alone (an entry pushed after them,
    /// such as a tail's own, is not what the code at `ret` did).
    fn tail_bound_in(&mut self, ret: usize, n: usize) {
        if let Some(k) = self.bounds[..n]
            .iter()
            .rposition(|(h, _)| *h as usize <= ret)
        {
            let g = self.bounds[k].1;
            self.bounds.push((self.a.pos() as u32, g));
            // (Config::statemap: the tail's state at its start is its instruction's)
            if let Some(&st) = super::statemap::record(&self.states, k) {
                self.states.push(((self.bounds.len() - 1) as u32, st));
            }
        }
    }

    /// `Config::statemap`: the state record of the instruction whose bounds entry was just
    /// pushed, made at its start (none when its state is tier 1's).
    fn note_state(&mut self) {
        if !self.sm {
            return;
        }
        if let Some(st) = self.insn_state() {
            if !(self.cform_entry.is_some()
                && self.cform.is_some()
                && st.ymm_dirty == 0
                && st.mm_dirty == 0
                && st.se_owed == 0)
            {
                self.other_records = true;
            }
            self.states.push(((self.bounds.len() - 1) as u32, st));
        }
    }

    /// The state at the start of the instruction being translated that is not in its tier-1
    /// home (the TIER3 interface, §3.2): the flags (FLAGS2: in NZCV or pending) and the YMM
    /// upper halves only in pool registers (YWB). None: canonical.
    fn insn_state(&mut self) -> Option<super::statemap::InsnState> {
        use super::statemap::{FlagsAt, InsnState, Loc};
        let mut st = InsnState::CANONICAL;
        if self.cfg.ywb {
            (st.ymm_dirty, st.ymm_reg) = self.yc.record();
        }
        if self.mmxr_on() {
            (st.mm_dirty, st.mm_reg) = self.yc.mm_record();
            st.se_owed = self.yc.se_record();
        }
        // (FLAGS2: the producer whose record is pending)
        if let Some(f) = self.f2_state() {
            st.flags = f;
        } else if self.cfg.statemap_shadow
            && self.cfg.fault_flags
            && let Some((kind, size)) = self.known
            && (crate::flags::ADD..=crate::flags::SBB).contains(&kind)
        {
            // (the test hook: the stored record named as pending, the same values)
            st.flags = FlagsAt::Pending {
                kind: kind as u8,
                size,
                res: Loc::Reserved(FRES as u8),
                src1: Loc::Reserved(FS1 as u8),
                src2: Loc::Reserved(FS2 as u8),
            };
        }
        (!st.is_canonical()).then_some(st)
    }

    /// `Config::statemap`: the state is canonical from here to the next bounds entry: a second
    /// bounds entry of the current instruction, without a record.
    pub(super) fn state_point(&mut self) {
        if let Some(&(_, g)) = self.bounds.last() {
            self.bounds.push((self.a.pos() as u32, g));
        }
    }

    /// `Config::statemap`: make the state canonical where code leaves the translation's
    /// registers to other code (a helper call, a dispatcher exit, an ARM64EC call) while the
    /// current instruction's record is not: the flags stored as the lazy record (FLAGS2), the
    /// dirty upper halves stored (YWB, `Tr::yflush`), then a state point. Nothing without a
    /// record (no code: the default-off identity).
    fn state_canon(&mut self) {
        // (FLAGS2: a pending record written whatever the record in force, so no helper call or
        // exit runs with it unwritten; the test hook's pending record is the stored one)
        self.f2_canon();
        // (Config::rmw_pend: if an earlier dropped record left guest data in FOP, reset FOP
        // before leaving to a helper, exit stub, link slot, or native code)
        self.fop_clear_if_dirty();
        // (the record in force: the last bounds entry's; a state point has none)
        let last = self.bounds.len().wrapping_sub(1);
        if !self.sm || self.states.last().is_none_or(|s| s.0 as usize != last) {
            return;
        }
        if self.yc.has_dirty() || self.yc.has_mm_dirty() {
            self.yflush();
        }
        self.state_point();
    }

    /// NZCV-CARRIER: the guest flags into the carrier for a
    /// block edge, from whatever form the translation holds them in (a deferred or pending
    /// record, the record of a known kind or of one known only at run time): host NZCV (N = SF,
    /// Z = ZF, C = NOT CF, V = OF), PF's source in FRES and AF's in FS1. `held`: host NZCV still
    /// holds the last producer's flags (its host op's form, as `nz_map` reads them). Writes
    /// FRES, FS1, FS2, x17 and NZCV alone (the materialize helper a rare kind takes keeps T0,
    /// T1 and x16 on the host stack); FOP keeps a valid kind (a target that saves nothing may
    /// leave to Rust with it: crate::flags reads any record without a panic); no word can
    /// fault. Afterwards the flags are in the carrier alone (`carried`): the registers hold no
    /// record.
    /// OPT-X64 CARRIER_EDGE_TRIM: a loop head (`yc_head` / `warm_head`) reachable from a
    /// record-preserving back edge may be entered on iteration 2+ with any valid lazy record in
    /// `FOP/FRES/FS1/FS2` and arbitrary host `NZCV`. Clear every piece of static flag state so
    /// any prefix consumer or exit takes the run-time-kind path.
    pub(super) fn clear_lazy_head_flags(&mut self) {
        debug_assert!(
            self.cform.is_none()
                && self.cform_entry.is_none()
                && self.f2.is_none()
                && self.exit_rec.is_none(),
            "CARRIER_EDGE_TRIM: live flag state at loop head"
        );
        self.known = None;
        self.nzcv = None;
        self.nz_cur = None;
        self.nzcv_live_from = None;
        self.f2 = None;
        self.fop_stale = false;
        self.f2_nz = None;
        self.cform = None;
        self.cform_entry = None;
        self.exit_rec = None;
        self.exit_known = None;
        self.edge_held = None;
        self.nz_back = None;
    }

    /// Decode the target word index of an AArch64 PC-relative branch (`B`, `B.cond`, `CBZ`/`CBNZ`,
    /// `TBZ`/`TBNZ`) at word index `idx`, if `w` is one.
    fn branch_target(idx: usize, w: u32) -> Option<usize> {
        let imm = if (w >> 26) == 0b00_0101 {
            // B imm26
            (((w as i32) << 6) >> 6) as isize
        } else if ((w >> 24) == 0b0101_0100 && (w & 0x10) == 0) || ((w >> 25) & 0x3f) == 0b01_1010 {
            // B.cond imm19 / CBZ / CBNZ imm19
            ((((w >> 5) as i32) << 13) >> 13) as isize
        } else if ((w >> 25) & 0x3f) == 0b01_1011 {
            // TBZ / TBNZ imm14
            ((((w >> 5) as i32) << 18) >> 18) as isize
        } else {
            return None;
        };
        idx.checked_add_signed(imm)
    }

    fn nzcv_intact(&self) -> bool {
        if self.known != Some((NZCV, 8)) {
            return false;
        }
        let Some(w0) = self.nzcv_live_from else {
            return false;
        };
        let b0 = w0 * 4;
        if self.warm_head.is_some_and(|(head, _)| head >= b0)
            || self.yc_head.is_some_and(|(_, head, _)| head >= b0)
            || self.zone_in.is_some_and(|zi| zi >= b0)
            || self.zone_self.iter().any(|&p| p >= b0)
            // Note: `zone_x` only records outgoing express exits to other blocks' `zone_entry`
            // stubs and never branches back into this block.
            || self.steady_head.is_some_and(|sh| sh >= b0)
            || self.loop_head.is_some_and(|lh| lh >= b0)
            || self.mmxr_body.is_some_and(|(body, _)| body >= b0)
            || self.conts.iter().any(|&(p, _)| p >= b0)
            || self.nan_slow.iter().any(|&(_, ret, _, _, _)| ret >= b0)
            || self.nan_slow2.iter().any(|s| s.ret >= b0)
            || self.div_tail.iter().any(|d| d.done >= b0)
            || self.x87_tail.iter().any(|t| t.joins_at_or_after(b0))
            // Open runs (`defer`, `x87_scr`, `x87_f64_join`, `x87_xit`) have no branch-in target
            // inside the current window: their join/return lands strictly after the run/slot ends,
            // while any already-recorded back-targets live in `deferred`, `x87_scr_done`,
            // `x87_xits`, and `x87_f64_done`.
            || self.deferred.iter().any(|r| r.joins_at_or_after(b0))
            || self.x87_scr_done.iter().any(|r| r.joins_at_or_after(b0))
            || self.x87_scr_slow.iter().any(|&(at, _)| at >= b0)
            || self.x87_xits.iter().any(|&(p, _)| p + 4 >= b0)
            || self.x87_f64_done.iter().any(|d| d.joins_at_or_after(b0))
            || self.pool_reloads.iter().any(|&(_, _, back, _)| back >= b0)
            || self.ind_miss.iter().any(|&(_, join)| join >= b0)
            || self.ics.iter().any(|ic| ic.join.is_some_and(|j| j >= b0))
        {
            return false;
        }
        // Any forward branch from before `w0` landing at or after `w0` is a join whose incoming
        // path bypassed `carrier_save()`.
        if self
            .a
            .code
            .iter()
            .take(w0)
            .enumerate()
            .any(|(i, &w)| Self::branch_target(i, w).is_some_and(|t| t >= w0))
        {
            return false;
        }
        if avx::calls_out(&self.a.code, &self.relocs, w0) {
            return false;
        }
        self.a.code[w0..].iter().enumerate().all(|(off, &w)| {
            if flags2::nzcv_writer(w) {
                return false;
            }
            // Reject every branch or system transfer ((w >> 26) & 0b111 == 0b101) except a
            // one-way `Inl::Ret` guard miss `cbnz` (leaves permanently on miss, never touches
            // NZCV on the fall-through).
            if (w >> 26) & 0b111 == 0b101 {
                let pos = (w0 + off) * 4;
                return self.inl_miss.iter().any(|m| m.0 == pos);
            }
            true
        })
    }

    /// Decode the target word index of an AArch64 `ADR Xd, label` (excluding `ADRP`) at word
    /// index `idx` when its PC-relative byte offset is 4-byte aligned.
    #[cfg(debug_assertions)]
    fn adr_target(idx: usize, w: u32) -> Option<usize> {
        if (w & 0x9f00_0000) != 0x1000_0000 {
            return None;
        }
        let immlo = (w >> 29) & 3;
        let immhi = (w >> 5) & 0x7_ffff;
        let raw = (immhi << 2) | immlo;
        let delta = (((raw as i32) << 11) >> 11) as isize;
        if (delta & 3) != 0 {
            return None;
        }
        idx.checked_add_signed(delta >> 2)
    }

    /// Row 989 L1 structural check: after every branch and `ADR` in the block (including all
    /// [`Tr::finish`] stubs and tails, before trailing literal/run-table data words) has been
    /// placed and patched, verify that no control-flow target lands in any trimmed NZCV window
    /// `[start, end]`:
    /// - `start` is the first word after `carrier_save()` (`mrs x7, nzcv; movz x13, #NZCV`).
    /// - `end` is the word at which `msr nzcv, x7` was omitted (immediately before the consumer
    ///   or edge; `start <= end`, with `start == end` for a zero-word body such as bare `jmp`).
    /// - Any PC-relative branch (`B`, `B.cond`, `CBZ`/`CBNZ`, `TBZ`/`TBNZ`) targeting `start..=end`
    ///   would bypass `carrier_save()` and reach the omitted `msr nzcv, x7` with stale host NZCV.
    /// - Any `ADR` targeting `start..end` (or targeting `end` when `end * 4` is not link-slot
    ///   metadata in `out_slots` / `out_ics`) would hand a continuation/return target inside the
    ///   trimmed window.
    #[cfg(debug_assertions)]
    fn verify_nzcv_trim_windows(&self, code_words: usize) {
        if self.a.lost_reach || self.nzcv_trim_windows.is_empty() {
            return;
        }
        for (idx, &w) in self.a.code[..code_words].iter().enumerate() {
            let byte_pos = idx * 4;
            // Skip unplaced external stub branches (patched only by Out::place) and inline-cache
            // 8-byte data slots embedded inside `ic_tails()`.
            if self.relocs.iter().any(|r| r.0 as usize == byte_pos)
                || self
                    .out_ics
                    .iter()
                    .any(|&(_, at)| byte_pos == at as usize || byte_pos == at as usize + 4)
            {
                continue;
            }
            if let Some(t) = Self::branch_target(idx, w) {
                for &(start, end) in &self.nzcv_trim_windows {
                    debug_assert!(
                        !(start..=end).contains(&t),
                        "CARRIER_EDGE_TRIM: branch at word {idx} ({w:#010x}) targets word {t} inside trimmed NZCV window [{start}, {end}] (rip={:#x})",
                        self.start,
                    );
                }
            } else if let Some(t) = Self::adr_target(idx, w) {
                for &(start, end) in &self.nzcv_trim_windows {
                    let is_link_meta = t == end
                        && (self.out_slots.iter().any(|s| s.0 as usize == t * 4)
                            || self.out_ics.iter().any(|ic| ic.0 as usize == t * 4));
                    debug_assert!(
                        !(start..=end).contains(&t) || is_link_meta,
                        "CARRIER_EDGE_TRIM: ADR at word {idx} ({w:#010x}) targets word {t} inside trimmed NZCV window [{start}, {end}] (rip={:#x})",
                        self.start,
                    );
                }
            }
        }
    }

    /// Emit the carrier conversion from a canonical lazy record (`FOP/FRES/FS1/FS2`) whose
    /// compile-time kind/size is `known` (and optional `held` host NZCV). Shared by
    /// [`Tr::carrier_out`] and [`Tr::finish`]'s cold `inl_miss` tails.
    fn carrier_from_record(&mut self, known: Option<(u64, u8)>, held: Option<u64>) {
        if carrier_known(&mut self.a, known, held) {
            return;
        }
        // a kind known only at run time, or a rare one: the common kinds inline
        // (carrier_dynamic), a materialized state from RFLAGS, else the materialize
        // helper first
        let done = if known.is_none() {
            let mut d = carrier_dynamic(&mut self.a);
            if self.cfg.carrier_dyn_ext {
                // No code after carrier_out (or inl_miss -> stubs.indirect) reads x30, whatever
                // the run-time kind: ring_push uses T0/T1/RING/X17, Op::Ret returns via `ret T1`,
                // stubs.indirect returns via `br T1`, and ind_miss sets x30 itself right before
                // its branch to the stub.
                let fall = self.a.cbz_fwd(false, false, X17);
                self.bl_to(self.stubs.carrier_dyn);
                d.push(self.a.cbz_fwd(false, true, X17));
                let here = self.a.pos();
                self.a.fix_bcond(fall, here);
            }
            d
        } else {
            Vec::new()
        };
        self.a.tst_imm(true, FOP, 0xff);
        let rf = self.a.bcond_fwd(Cond::Eq);
        self.a.stp_pre(T0, T1, a64::SP, -32);
        self.a.stp(X16, X17, a64::SP, 16);
        self.call_helper(super::HostSlot::Materialize, 8);
        self.a.ldp(X16, X17, a64::SP, 16);
        self.a.ldp_post(T0, T1, a64::SP, 32);
        let here = self.a.pos();
        self.a.fix_bcond(rf, here);
        carrier_from_rflags(&mut self.a);
        let here = self.a.pos();
        for p in done {
            self.a.fix_bcond(p, here);
        }
    }

    fn carrier_out(&mut self, mut held: Option<u64>) {
        if self.cform_out() {
            self.known = None;
            self.nzcv_live_from = None;
            self.nzcv = None;
            self.nz_cur = None;
            self.carried = true;
            return;
        }
        let k = self.a.tag(cause::FLAGS);
        let at = self.a.code.len();
        if let Some(op) = self.exit_rec.as_ref().map(|e| e.0.op) {
            // (CMP/TEST's record words leave NZCV alone; INC/DEC's CF save may not)
            if !matches!(op, Op::Cmp | Op::Test) {
                held = None;
            }
            self.exit_record();
        }
        // (host NZCV holding a producer's flags with neither a known record nor a pending one:
        // its record elided, which only a target that reads no flag allows)
        debug_assert!(
            !(self.known.is_none() && held.is_some() && self.f2.is_none()),
            "NZCV-CARRIER: carrier_out with NZCV held and no record"
        );
        let pend_done = match self.f2.take() {
            Some(p) if self.carrier_pending(p) => true,
            Some(p) => {
                self.f2 = Some(p);
                self.f2_canon();
                false
            }
            None => false,
        };
        self.f2 = None;
        let known = self.known;
        if !pend_done {
            let ok = held.is_none() || self.f2_nz_holds(at);
            debug_assert!(
                ok,
                "NZCV-CARRIER: carrier_out emitted an NZCV writer before carrier_known"
            );
            held = held.filter(|_| ok);
        }
        match known {
            _ if pend_done => {}
            Some((NZCV, 8)) if self.cfg.carrier_edge_trim && self.nzcv_intact() => {
                #[cfg(debug_assertions)]
                if let Some(w0) = self.nzcv_live_from {
                    self.nzcv_trim_windows.push((w0, self.a.code.len()));
                }
            }
            known => self.carrier_from_record(known, held),
        }
        self.known = None;
        self.nzcv_live_from = None;
        self.nzcv = None;
        self.nz_cur = None;
        self.carried = true;
        self.a.untag(k);
    }

    /// [`Tr::carrier_out`] for a pending FLAGS2 producer whose host NZCV still holds its
    /// flags (32/64 bits): the carrier from its registers, without the record. False: not
    /// this form (the caller writes the record).
    fn carrier_pending(&mut self, p: flags2::Pend) -> bool {
        use flags2::PLoc;
        let nz = self.f2_nz.is_some_and(|at| self.f2_nz_holds(at));
        let PLoc::R(res) = p.res else {
            return false;
        };
        if !nz || p.size < 4 || !matches!(p.kind, SUB | ADD | LOGIC) {
            return false;
        }
        if p.kind == LOGIC {
            self.a.cfinv();
            if res != FRES {
                self.a.mov(true, FRES, res);
            }
            self.a.mov(true, FS1, FRES);
        } else {
            let PLoc::R(a) = p.src1 else {
                return false;
            };
            if p.kind == ADD {
                self.a.cfinv();
            }
            if self.cfg.carrier_rec {
                // (CARRIER_REC: AF's source needs bit 4 alone: an immediate's other bits never
                // reach it; f2_plan never puts the result in FS1, which is written first)
                debug_assert!(res != FS1, "a pending result in FS1");
                match p.src2 {
                    PLoc::R(b) => self.a.eor(true, FS1, a, b),
                    PLoc::Imm(v) if v & 0x10 != 0 => {
                        let ok = self.a.eor_imm(true, FS1, a, 0x10);
                        debug_assert!(ok);
                    }
                    PLoc::Imm(_) if a != FS1 => self.a.mov(true, FS1, a),
                    PLoc::Imm(_) => {}
                    PLoc::None => unreachable!("ADD and SUB keep their second operand"),
                }
                if res != FRES {
                    self.a.mov(true, FRES, res);
                }
                self.fop_clear_if_dirty();
                return true;
            }
            match p.src2 {
                PLoc::R(b) => self.a.eor(true, X17, a, b),
                PLoc::Imm(v) => {
                    self.a.mov_imm(true, X17, v);
                    self.a.eor(true, X17, a, X17);
                }
                PLoc::None => unreachable!("ADD and SUB keep their second operand"),
            }
            if res != FRES {
                self.a.mov(true, FRES, res);
            }
            self.a.mov(true, FS1, X17);
        }
        self.fop_clear_if_dirty();
        true
    }

    /// NZCV-CARRIER: the carrier's record form (contract §1: `mrs x7, nzcv; movz x13, #NZCV`),
    /// where a block entry, a call continuation or a back edge's path that goes on needs the
    /// record (FRES and FS1 are the carrier's already). The translation then knows a record of
    /// kind NZCV and host NZCV holding its flags for the next instruction.
    fn carrier_save(&mut self) {
        let k = self.a.tag(cause::FLAGS);
        self.a.mrs_nzcv(FS2);
        self.a.movz(true, FOP, NZCV_OP as u32, 0);
        self.fop_stale = false;
        self.a.untag(k);
        // (STATEMAP: the record in force at this instruction's start named the flags where
        // they were before the carrier rewrote FRES, FS1, FS2 and FOP; the stored record is now
        // the flags exactly, so a raising word after this (PUSHF's store) applies a record whose
        // flags are stored and whose YMM, MM and owed-SE state is the one in force)
        let last = self.bounds.len().wrapping_sub(1);
        if let Some(&(_, st)) = self
            .states
            .last()
            .filter(|s| self.sm && s.0 as usize == last)
        {
            self.state_point();
            let st = super::statemap::InsnState {
                flags: super::statemap::FlagsAt::Stored,
                ..st
            };
            if !st.is_canonical() {
                self.states.push(((self.bounds.len() - 1) as u32, st));
            }
        }
        self.known = Some((NZCV, 8));
        self.f2 = None;
        self.cform = None;
        self.cform_entry = None;
        self.exit_rec = None;
        self.nzcv = Some(NZCV);
        self.carried = false;
        self.nzcv_live_from = Some(self.a.code.len());
    }

    /// NZCV-CARRIER: the producer kind whose flags host NZCV still holds right now (in `nz_map`'s
    /// form), for a block-ending Jcc's exit slots ([`Tr::edge_held`]).
    fn f2_still_held(&self) -> bool {
        self.f2.is_some() && self.f2_nz.is_some_and(|at| self.f2_nz_holds(at))
    }

    fn exit_held(&self) -> Option<u64> {
        if let Some(p) = self.f2 {
            (p.size >= 4
                && matches!(p.kind, SUB | ADD | LOGIC)
                && self.f2_nz.is_some_and(|at| self.f2_nz_holds(at)))
            .then_some(p.kind)
        } else {
            self.nz_cur
        }
    }

    /// NZCV-CARRIER Z2 / held2 rule: a Jcc's taken edge never runs [`Tr::exit_record`], so it
    /// passes the held host-NZCV producer kind to [`Tr::carrier_edge`] only when no exit record
    /// was pending (`!had_exit_rec`) and a record is present to convert from (`known` or
    /// `exit_known`). Shared by the plain `Op::Jcc` arm and the unit-fork `Taken::Exit` arm.
    fn taken_edge_held(&self, kept: Option<u64>, had_exit_rec: bool) -> Option<u64> {
        taken_edge_held(
            kept,
            had_exit_rec,
            self.known.is_some(),
            self.exit_known.is_some(),
        )
    }

    /// NZCV-CARRIER: the flags into the carrier for an edge to `target` from code that goes on
    /// with them as they are (a slot after a B.cond): the translation's state stays. Nothing
    /// when the target reads no flag or the carrier is there already.
    fn carrier_edge(&mut self, target: u64) {
        let written = self.exit_known.take();
        // (held only with a record to convert: an elided one leaves NZCV alone, row 710 M1)
        let held = self
            .edge_held
            .take()
            .filter(|_| self.known.is_some() || self.f2.is_some() || written.is_some());
        if !self.carrier || self.carried || self.jit.live_in(target, 2) == 0 {
            return;
        }
        self.carrier_keep(written, held);
    }

    /// [Tr::carrier_out] on a path that leaves while the translation goes on with its state
    /// (the record that `written` names, when one was written for the edge).
    pub(super) fn carrier_keep(&mut self, written: Option<(u64, u8)>, held: Option<u64>) {
        let state = (
            self.known,
            self.f2,
            self.fop_stale,
            self.f2_nz,
            self.nzcv,
            self.nz_cur,
            self.exit_rec,
            self.cform,
        );
        if written.is_some() {
            self.known = written;
        }
        self.carrier_out(held);
        (
            self.known,
            self.f2,
            self.fop_stale,
            self.f2_nz,
            self.nzcv,
            self.nz_cur,
            self.exit_rec,
            self.cform,
        ) = state;
    }

    /// NZCV-CARRIER, after [`Tr::carrier_out`] at a block-ending branch: its condition reads the
    /// carrier (SUB-form NZCV, no word). A parity condition's compare clobbers NZCV: it goes to
    /// FOP first, which the slots put back (`nz_back`).
    fn carrier_cond_prep(&mut self, cc: u8) {
        // (no record: a parity condition takes FRES, the carrier's PF source, any other kind's
        // NZCV arm is not reached with `nz_cur` set)
        self.known = Some((NZCV, 8));
        self.nzcv_live_from = None;
        if cc >> 1 == 5 {
            // (T1: free at a block's end; FOP keeps a valid kind for Rust)
            self.a.mrs_nzcv(T1);
            self.nz_back = Some(T1);
        } else {
            self.nz_cur = Some(NZCV);
        }
    }

    /// NZCV-CARRIER: a back edge's B.cond to `to`; when the condition's compare clobbered NZCV
    /// (`back` holds the carrier's), the taken path puts it back first.
    fn carrier_branch(&mut self, c: Cond, back: Option<R>, to: usize) {
        let Some(r) = back else {
            let from = self.a.pos();
            self.a.bcond(c, from, to);
            return;
        };
        let p = self.a.bcond_fwd(c.invert());
        self.a.msr_nzcv(r);
        let from = self.a.pos();
        self.a.b(from, to);
        let here = self.a.pos();
        self.a.fix_bcond(p, here);
    }

    /// An exit into Rust through the exit stub: with the flags in the carrier (`carried`),
    /// its record form first (contract inv. 3).
    fn exit_into_rust(&mut self, carried: bool) {
        if carried {
            self.a.mrs_nzcv(FS2);
            self.a.movz(true, FOP, NZCV_OP as u32, 0);
        }
        let was = std::mem::replace(&mut self.carried, false);
        self.b_to(self.stubs.exit);
        self.carried = was;
    }

    fn finish(&mut self) {
        // (Config::ywb: fault exits recorded from here on store the halves of the last mark;
        // a block that ends with unstored upper halves goes again without YWB, never with a
        // guest state lost)
        if self.cfg.ywb && !self.ywb_failed && self.ymarks.last().is_some_and(|m| m.1 != 0) {
            debug_assert!(false, "YWB: a block ends with unstored upper halves");
            self.ywb_failed = true;
        }
        self.fin = self.a.pos() as u32;
        self.carried = false;
        self.nzcv_live_from = None;
        // (Config::statemap: out-of-line code without a bounds entry of its own is entered only
        // from canonical state, and maps to this state point instead of the last record)
        if self.sm
            && self
                .states
                .last()
                .is_some_and(|s| s.0 as usize == self.bounds.len().wrapping_sub(1))
        {
            self.state_point();
        }
        // the x87 tails first: their branches' reach (translate/x87.rs `x87_tails_if_far`)
        // does not count the stubs below; then the screened x87 runs' rollbacks and second
        // passes, each with its own tails
        self.a.tag_class(cause::X87_TAIL, class::X87);
        self.x87_tails(false);
        self.a.tag_class(cause::X87_RUN, class::X87);
        self.x87_run_replays();
        self.x87_f64_stubs();
        self.div_tails();
        self.a.tag_class(cause::LINK, class::NONE);
        let mut slots = std::mem::take(&mut self.slots);
        self.out_slots.clear();
        self.out_slots
            .extend(slots.iter().map(|&(p, t, call)| (p as u32, t, call)));
        for &(p, target, call) in &slots {
            let stub = self.a.pos();
            self.a.patch(
                p,
                if call {
                    a64::bl_word(p, stub)
                } else {
                    a64::b_word(p, stub)
                },
            );
            let carried = self.carrier && self.slots_c.contains(&p);
            // (dead-target cold link stub: tag X17 so the run loop resets FOP = MATERIALIZED
            // in Rust with zero extra code words)
            let dead = !carried
                && !self.cfg.single_step
                && self.may_tear()
                && self.jit.live_in(target, 2) == 0;
            self.guest_imm(X16, target);
            if self.cfg.link {
                let d = p as i64 - self.a.pos() as i64;
                self.a.adr(X17, d);
                let tag = if dead {
                    EXIT_LINK | EXIT_LINK_DEAD
                } else {
                    EXIT_LINK
                };
                let ok = self.a.orr_imm(true, X17, X17, tag);
                debug_assert!(ok);
            } else {
                let tag = if dead { EXIT_CODE_DEAD } else { 0 };
                self.a.movz(true, X17, tag as u32, 0);
            }
            self.exit_into_rust(carried);
        }
        if self.slots.is_empty() {
            slots.clear();
            self.slots = slots;
        }
        self.ic_inl_tails();
        self.a.tag_class(cause::EXIT, class::NONE);
        // the call continuations' exits (Config::call_cont): a plain dispatch at the guest
        // address after the call, for returns into a dropped block
        let mut conts = std::mem::take(&mut self.conts);
        for &(p, next) in &conts {
            self.out_conts.push((p as u32, self.a.pos() as u32));
            self.guest_imm(X16, next);
            self.a.movz(true, X17, 0, 0);
            // (entered by a return: the carrier)
            self.exit_into_rust(self.carrier);
        }
        if self.conts.is_empty() {
            conts.clear();
            self.conts = conts;
        }
        if let Some((p, rip)) = self.safe_point.take() {
            // (NZCV-CARRIER: the entry's check before its save, the carrier; the loop head's
            // after it, the record form: an exit each. When entry flags are dead, every safe-point
            // exit tags X17 with EXIT_CODE_DEAD so the run loop resets FOP = MATERIALIZED in Rust
            // with zero extra code words)
            let dead = !self.entry_flags_live && self.may_tear();
            let mut exits = vec![(vec![p], self.carrier && !dead)];
            if let Some((_, _, h)) = self.yc_head {
                if self.carrier && !dead {
                    exits.push((vec![h], false));
                } else {
                    exits[0].0.push(h);
                }
            }
            if let Some((_, w)) = self.warm_head {
                if self.carrier && !dead {
                    exits.push((vec![w], false));
                } else {
                    exits[0].0.push(w);
                }
            }
            for (ps, carried) in exits {
                let here = self.a.pos();
                for p in ps {
                    self.a.fix_bcond(p, here);
                }
                self.guest_imm(X16, rip);
                // dispatch exit: the run loop sees the request (a single-step block says that
                // its instruction did not run)
                let mut why = if self.cfg.single_step { EXIT_SAFE } else { 0 };
                if dead {
                    why |= EXIT_CODE_DEAD;
                }
                self.a.movz(true, X17, why as u32, 0);
                self.exit_into_rust(carried);
            }
        }
        if self.un.is_some() {
            self.unit_exits();
        }
        if !self.stale.is_empty() {
            // the entry check found other bytes: out before anything ran, to be dropped
            let here = self.a.pos();
            for p in std::mem::take(&mut self.stale) {
                self.a.fix_bcond(p, here);
            }
            // (dead-entry stale exit: tag X17 so the run loop resets FOP = MATERIALIZED)
            let dead = !self.entry_flags_live && self.may_tear();
            self.guest_imm(X16, self.start);
            let code = (super::SMC_STALE << 2 | EXIT_FAULT) | if dead { EXIT_CODE_DEAD } else { 0 };
            self.a.mov_imm(true, X17, code);
            self.b_to(self.stubs.exit);
        }
        self.ic_tails();
        self.a.tag_class(cause::INDIRECT, class::NONE);
        for (p, join) in std::mem::take(&mut self.ind_miss) {
            let here = self.a.pos();
            self.a.fix_bcond(p, here);
            self.a.adr(30, join as i64 - here as i64);
            self.b_to(self.stubs.indirect);
        }
        // (Config::call_inline: the guards' misses, as a ring miss leaves)
        if !self.inl_miss.is_empty() {
            self.a.tag_class(cause::RET_CHECK, class::NONE);
        }
        for (p, pend, cold_carrier) in std::mem::take(&mut self.inl_miss) {
            let here = self.a.pos();
            self.a.fix_bcond(p, here);
            // (I386-FSCOPE: the record pending at the RET, for the code it returns to; under
            // NZCV-CARRIER the miss is an edge, which takes the carrier from that record)
            if let Some(pend) = pend {
                self.f2_emit(pend);
                if self.carrier {
                    let ok = carrier_known(&mut self.a, Some(pend.emitted_known()), None);
                    debug_assert!(ok, "I386-FSCOPE: no carrier form for a pending kind");
                }
                self.state_point();
            }
            if self.cfg.count_ind {
                let c = if self.un.is_some() {
                    &CALLINL_UNIT_MISSES
                } else {
                    &CALLINL_MISSES
                };
                super::ic::count(&mut self.a, c);
            }
            // (OPT-X64 CARRIER_EDGE_TRIM: the hot path kept the lazy record; convert it to the
            // carrier on the cold miss edge, preserving x16 for stubs.indirect)
            if let Some(known) = cold_carrier {
                let saved = (self.f2.take(), self.cform.take());
                let k = self.a.tag(cause::FLAGS);
                self.carrier_from_record(known, None);
                self.a.untag(k);
                (self.f2, self.cform) = saved;
            }
            self.b_to(self.stubs.indirect);
        }
        // the deferred runs' rollbacks and second passes (whose NaN fixups and fault exits
        // follow with the others')
        self.a.tag_class(cause::NAN_RUN, class::NONE);
        self.run_replays();
        if self.pool_exhausted.is_some() {
            return;
        }
        self.a.tag_class(cause::NAN_CHECK, class::SSE);
        let slow = std::mem::take(&mut self.nan_slow);
        for (p, ret, dbl, a, b) in slow {
            let here = self.a.pos();
            self.a.fix_bcond(p, here);
            self.tail_bound(ret);
            if self.cfg.vra {
                let avoid = a.map_or(0u32, |r| 1 << r) | (1 << b);
                let sc = self.nan_stub_begin(avoid);
                #[cfg(debug_assertions)]
                let s0 = self.a.pos();
                self.save_nan_sc(sc);
                self.nan_fixup_with(dbl, a, b, sc);
                self.restore_nan_sc(sc);
                #[cfg(debug_assertions)]
                self.check_nan_stub_effects(s0, sc, 0);
            } else {
                self.nan_fixup(dbl, a, b);
            }
            let from = self.a.pos();
            self.a.b(from, ret);
        }
        self.a.tag_class(cause::NAN_CHECK, class::AVX);
        for n in std::mem::take(&mut self.nan_slow2) {
            let here = self.a.pos();
            self.a.fix_bcond(n.p, here);
            self.tail_bound(n.ret);
            if self.cfg.vra {
                let avoid = (1u32 << n.lo.0)
                    | (1u32 << n.lo.1)
                    | (1u32 << n.hi.0)
                    | (1u32 << n.hi.1)
                    | (1u32 << n.hi.2);
                let sc = self.nan_stub_begin(avoid);
                #[cfg(debug_assertions)]
                let s0 = self.a.pos();
                self.save_nan_sc(sc);
                self.nan_fixup2(&n, sc);
                self.restore_nan_sc(sc);
                #[cfg(debug_assertions)]
                self.check_nan_stub_effects(s0, sc, 1u32 << n.hi.2);
            } else {
                self.nan_fixup2(&n, [18, 19, 20, 21, 22]);
            }
            let from = self.a.pos();
            self.a.b(from, n.ret);
        }
        // (Config::mmxr: an MMX run entry's helper path, its copies back in their registers)
        for (p, yc, ret, next) in std::mem::take(&mut self.pool_reloads) {
            let here = self.a.pos();
            self.a.fix_bcond(p, here);
            // (the helper ran the instruction and stored everything: the next one's, canonical)
            self.bounds.push((here as u32, next));
            #[cfg(debug_assertions)]
            let s0 = self.a.pos();
            self.pool_reload(&yc);
            #[cfg(debug_assertions)]
            if self.cfg.vra {
                let allowed = yc.live_phys_mask();
                for (wi, &w) in self.a.code.iter().enumerate().skip(s0 / 4) {
                    let hit = super::statemap::effects(w).v & !allowed;
                    assert_eq!(
                        hit, 0,
                        "VRA debug guard: pool_reload word {wi} ({w:#010x}) wrote {hit:#010x} \
                         outside yc live mask {allowed:#010x}"
                    );
                }
            }
            let from = self.a.pos();
            self.a.b(from, ret);
        }
        self.a.tag_class(cause::EXIT, class::NONE);
        let mut faults = std::mem::take(&mut self.faults);
        for (j, &(p, rip, ref kind)) in faults.iter().enumerate() {
            let stub = self.a.pos();
            // the recorded branch is a CBNZ/B.cond (imm19 at bit 5)
            self.a.fix_bcond(p, stub);
            // (a fault in a deferred run's first pass after a NaN: its second pass instead)
            self.run_fault_check(j);
            // (Config::flags2: the record pending at its instruction; Config::ywb: the halves
            // of the record in force when it was recorded)
            let f2 = self.f2_faults.iter().find(|f| f.0 == j).map(|f| f.1);
            if let Some(pend) = f2 {
                self.f2_emit(pend);
            }
            let stored = self.cfg.ywb && self.ywb_fault_stores(j);
            if f2.is_some() || stored {
                self.state_point();
            }
            self.guest_imm(X16, rip);
            match kind {
                FaultExit::Dynamic => {
                    self.a.lsl_imm(true, X17, T0, 2);
                    self.a.orr_imm(true, X17, X17, EXIT_FAULT);
                }
                FaultExit::Fixed(code) => self.a.mov_imm(true, X17, code << 2 | EXIT_FAULT),
                FaultExit::Request(fence) => {
                    if *fence {
                        self.a.dmb_ish();
                    }
                    self.a.movz(true, X17, super::EXIT_DISPATCH as u32, 0);
                }
            }
            #[cfg(debug_assertions)]
            if self.cfg.vra {
                let pool_mask = 0x3fffu32 << 18;
                for (wi, &w) in self.a.code.iter().enumerate().skip(stub / 4) {
                    let hit = super::statemap::effects(w).v & pool_mask;
                    assert_eq!(
                        hit, 0,
                        "VRA debug guard: fault stub {j} word {wi} ({w:#010x}) clobbered pool \
                         regs {hit:#010x}"
                    );
                }
            }
            self.b_to(self.stubs.exit);
        }
        if self.faults.is_empty() {
            faults.clear();
            self.faults = faults;
        }
        if let Some(p) = self.t2f_ask.take() {
            // (Config::tier2_func) the counter ran out: out before anything ran, to ask
            // (NZCV-CARRIER: the counter sits before the entry's save, so the flags leave in
            // the carrier when live; when entry flags are dead, tag X17 with EXIT_CODE_DEAD so
            // the run loop resets FOP = MATERIALIZED in Rust)
            let here = self.a.pos();
            self.a.fix_any(p, here);
            let dead = !self.entry_flags_live && self.may_tear();
            self.guest_imm(X16, self.start);
            let code = (super::T2F_ASK << 2 | EXIT_FAULT) | if dead { EXIT_CODE_DEAD } else { 0 };
            self.a.mov_imm(true, X17, code);
            self.exit_into_rust(self.carrier && !dead);
        }
        #[cfg(debug_assertions)]
        self.verify_nzcv_trim_windows(self.a.code.len());
        // last: the return-address literals (Config::call_lit), then the runs' table for the
        // guest-fault handler (data words at the code's end)
        self.a.tag_class(cause::DATA, class::NONE);
        for (p, v) in std::mem::take(&mut self.lits32) {
            let at = self.a.pos();
            self.a.fix_bcond(p, at);
            self.a.e(v);
        }
        self.run_table();
    }

    /// X-reg `rd` = host address `v`, standing for `rel` (a fixed sequence, recorded).
    ///
    /// Invariant (the persistent translated-code cache, x86-emulator.md 10.10): a host value
    /// particular to this process reaches generated code only through here (per-block values,
    /// relocated) or [`Tr::host_addr`] (process-wide values, from the data area), and branches
    /// to stubs only through [`Tr::b_to`] / [`Tr::bl_to`]. (One debug-mode exception:
    /// `Config::count_insns` embeds `coverage::EXECUTED`'s address; the cache never saves or
    /// loads code of that mode.) Callers pass the value through
    /// [`Tr::hv`] where they read it, so the perturbation check (`VMMATE_X86_TC_PERTURB`) moves
    /// it at its source and a site that bypasses this function shows.
    fn host_imm(&mut self, rd: R, rel: HostRel, v: u64) {
        self.hrelocs.push((self.a.pos() as u32, rel));
        self.a.mov_imm_fixed(rd, v);
    }

    /// X-reg `rd` = guest address `v`, derived from the block's own rip (a branch target, a
    /// return address, an exit or fault rip, a RIP-relative operand): a fixed MOVZ + 2 MOVK,
    /// recorded so that the persistent cache can load the block at another image base
    /// (x86-tso-cache.md). Invariant: every rip-derived address reaches generated code through
    /// here (tests/tc_shift.rs translates the same bytes at two bases and compares).
    /// 32-bit code keeps `mov_imm` (never position-independent).
    fn guest_imm(&mut self, rd: R, v: u64) {
        if self.cfg.bits32 || v >> 48 != 0 {
            self.nopic = true;
            self.a.mov_imm(true, rd, v);
            return;
        }
        self.grelocs.push(self.a.pos() as u32);
        self.a.mov_imm_fixed48(rd, v);
    }

    /// A direct transfer to ARM64EC code at `a` (the native predicate's positive answer, which
    /// the persistent cache re-checks at load).
    fn note_ec(&mut self, a: u64) {
        if self.jit.track_reads {
            self.jit.dry_ec.push(a);
        }
    }

    /// A host value as read for this translation: moved by the perturbation check's salt
    /// (`Jit::perturb_salt`, 0 except in its second translation).
    fn hv(&self, v: u64) -> u64 {
        v.wrapping_add(self.jit.perturb_salt)
    }

    /// Leave to the dispatcher for the guest address in X16 (no link, no prediction).
    fn dispatch_exit_body(&mut self) {
        self.state_canon();
        assert!(
            !self.yc.has_dirty(),
            "a dispatcher exit with unstored upper halves"
        );
        assert!(
            !self.yc.has_mm_dirty(),
            "a dispatcher exit with unstored MMX values"
        );
        self.a.movz(true, X17, 0, 0);
        self.b_to(self.stubs.exit);
    }

    /// [`Tr::dispatch_exit_body`] under cause exit (x86-emulator.md 10.46).
    fn dispatch_exit(&mut self) {
        let k = self.a.tag(cause::EXIT);
        self.dispatch_exit_body();
        self.a.untag(k);
    }

    /// Call the helper in host slot `f` (its address loaded from the data area: the same code
    /// in every process) with `arg`.
    fn call_helper_body(&mut self, f: super::HostSlot, arg: u64) {
        self.state_canon();
        self.a.ldr_uoff(8, T0, TBL, f.off());
        self.a.mov_imm(true, T1, arg);
        if f == super::HostSlot::Materialize && self.cfg.stub_mat {
            self.bl_to(self.stubs.materialize);
        } else {
            self.bl_to(self.stubs.helper);
        }
    }

    /// [`Tr::call_helper_body`] under cause helper (x86-emulator.md 10.46).
    fn call_helper(&mut self, f: super::HostSlot, arg: u64) {
        let k = self.a.tag(cause::HELPER);
        self.call_helper_body(f, arg);
        self.a.untag(k);
    }

    /// X-reg `r` = the host address in slot `s` of the data area.
    fn host_addr(&mut self, r: R, s: super::HostSlot) {
        self.a.ldr_uoff(8, r, TBL, s.off());
    }

    // ---- native implementations (native.rs; i386) ----

    /// The bound entry: the T0 fast path, then the T1 call; a decline falls through into the
    /// translation of the x86 body that follows.
    fn native_entry_body(&mut self, nb: &super::native::NativeBind, entry: u64) {
        use super::native::Intrinsic as I;
        let mut slow = Vec::new();
        self.crt_t1 = nb.f.is_some();
        // NZCV-CARRIER (plan §6 item 3): at a block's entry the flags' record form first (the
        // prologue's save when the x86 body reads them), which the compares, the loads that
        // may fault and the native code below leave alone; a call site's are in their record
        // form already. Every return and the tail call are edges (Tr::native_edge). When flags
        // are dead entering here (dead block entry `!entry_flags_live`, or dead direct call site
        // `flags_dead_in`), reset FOP = MATERIALIZED rather than saving uninitialized host NZCV
        // or handing a torn record to a fault or native_edge.
        if self.may_tear()
            && ((self.site_done.is_none() && !self.entry_flags_live)
                || (self.site_done.is_some() && self.flags_dead_in))
        {
            self.a.movz(true, FOP, MATERIALIZED as u32, 0);
            self.fop_stale = false;
        }
        // straight to the x86 body (past the T1 call)
        let mut body = Vec::new();
        if nb.thunk != 0 {
            // the import slot still names the export this native code stands for (else the
            // thunk's jmp reaches whatever the app put there): the bind-time export, so a slot
            // rewritten after `thunk_ok` read it goes to the body; the translation also goes
            // when that export's code changes (a hook on it)
            let v = nb.thunk_expect;
            self.deps.push(v);
            match nb.thunk_slot() {
                Some(slot) => {
                    self.a.mov_imm(true, X16, slot);
                    self.a.ldr_uoff(4, X16, X16, 0);
                }
                // (unreadable now: never equal, the body only)
                None => self.a.mov_imm(false, X16, (v ^ 1) & 0xffff_ffff),
            }
            self.a.mov_imm(false, X17, v);
            self.a.cmp(false, X16, X17);
            body.push(self.a.bcond_fwd(Cond::Ne));
        }
        if !matches!(
            nb.intrinsic,
            I::None
                | I::GetLastError
                | I::Memset
                | I::Memmove
                | I::Strlen
                | I::Memchr0
                | I::Strcmp
                | I::Strchr
                | I::Strrchr
                | I::Strcpy
                | I::Strcat
                | I::HeapAlloc
                | I::HeapFree
                | I::CrtMalloc
                | I::CrtFree
                | I::TlsGetValue
                | I::TlsSetValue
                | I::SetLastError
                | I::SListDepth
                | I::PeekNativeArg2
                | I::PeekNativeArg2Framed
                | I::Mul64
                | I::SListFlushEmpty
                | I::CrtCount0
                | I::Memcmp
                | I::Memchr
                | I::Wcslen
                | I::WcscmpSign
                | I::WcscmpDiff
                | I::Wcsnicmp
        ) {
            // the first argument: 4-byte aligned (else the slow path)
            self.a.ldur(4, X16, RSP_, 4);
            self.a.tst_imm(false, X16, 3);
            slow.push(self.a.bcond_fwd(Cond::Ne));
        }
        match nb.intrinsic {
            I::None => {}
            I::PeekFree => {
                self.a.ldr_uoff(4, X17, X16, 0);
                body.push(self.a.cbz_fwd(false, true, X17));
            }
            I::PeekNativeArg2 | I::PeekNativeArg2Framed => {
                // span-map kind of the block pointer: 1 (small) or 2 (own region) is native
                let off = if nb.intrinsic == I::PeekNativeArg2 {
                    12
                } else {
                    16
                };
                self.a.ldur(4, X16, RSP_, off);
                self.a.lsr_imm(false, X16, X16, 16);
                // the span map's host address: relocated with the binding's aux word
                self.host_imm(X17, HostRel::NativeAux(entry), self.hv(nb.aux));
                self.a.ldr_reg(4, X17, X17, X16, true);
                self.a.lsr_imm(false, X17, X17, 30);
                self.a.sub_imm(false, X17, X17, 1);
                self.a.cmp_imm(false, X17, 1);
                body.push(self.a.bcond_fwd(Cond::Hi));
            }
            I::InterlockedIncrement | I::InterlockedDecrement => {
                let inc = nb.intrinsic == I::InterlockedIncrement;
                if inc {
                    self.a.movz(false, X17, 1, 0);
                } else {
                    self.a.movn(false, X17, 0, 0);
                }
                self.a.ldopal(4, 0, X17, T0, X16);
                self.a.add(false, gp(0), T0, X17);
                self.native_return_imm(4);
            }
            I::InterlockedExchange | I::InterlockedExchangeAdd => {
                self.a.ldur(4, X17, RSP_, 8);
                if nb.intrinsic == I::InterlockedExchange {
                    self.a.swpal(4, X17, T0, X16);
                } else {
                    self.a.ldopal(4, 0, X17, T0, X16);
                }
                self.a.mov(false, gp(0), T0);
                self.native_return_imm(8);
            }
            I::InterlockedCompareExchange => {
                // (dest, exchange, comparand)
                self.a.ldur(4, X17, RSP_, 8);
                self.a.ldur(4, T0, RSP_, 12);
                self.a.casal(4, T0, X17, X16);
                self.a.mov(false, gp(0), T0);
                self.native_return_imm(12);
            }
            I::Memset => self.crt_memset(&mut slow),
            I::Memmove => self.crt_memmove(&mut slow),
            I::Strlen => self.crt_strlen(),
            I::Memchr0 | I::CrtCount0 => {
                self.a.ldur(4, X16, RSP_, 12);
                slow.push(self.a.cbz_fwd(false, true, X16));
                self.a.movz(false, gp(0), 0, 0);
                self.native_return_imm(0);
            }
            I::Memcmp => self.crt_memcmp(&mut slow),
            I::Memchr => self.crt_memchr(&mut slow),
            I::Strcmp => self.crt_strcmp(&mut slow),
            I::Strchr => self.crt_strchr(false, &mut slow),
            I::Strrchr => self.crt_strchr(true, &mut slow),
            I::Wcslen => self.crt_wcslen(&mut slow),
            I::WcscmpSign => self.crt_wcscmp(false, &mut slow),
            I::WcscmpDiff => self.crt_wcscmp(true, &mut slow),
            I::Wcsnicmp => self.crt_wcsnicmp(&mut slow),
            I::HeapAlloc => self.heap_alloc(None, &mut slow),
            I::CrtMalloc => {
                // (0: not known yet, a different code shape: not salted)
                let var = if nb.aux == 0 { 0 } else { self.hv(nb.aux) };
                self.heap_alloc(Some((var, entry)), &mut slow)
            }
            I::HeapFree => self.heap_free(false, &mut slow),
            I::CrtFree => self.heap_free(true, &mut slow),
            I::Strcpy => self.crt_strcpy(false, &mut slow),
            I::Strcat => self.crt_strcpy(true, &mut slow),
            I::GetLastError => {
                self.a.ldr_uoff(8, X16, ST, off::FS_BASE);
                self.a.ldr_uoff(4, gp(0), X16, 0x34);
                self.native_return_imm(0);
            }
            I::TlsGetValue | I::TlsSetValue => {
                self.teb_tls(nb.intrinsic == I::TlsSetValue, &mut slow)
            }
            I::SListDepth => {
                self.a.ldur(4, X16, RSP_, 4);
                slow.push(self.a.cbz_fwd(false, false, X16));
                self.a.tst_imm(false, X16, 7);
                slow.push(self.a.bcond_fwd(Cond::Ne));
                self.a.ldr_uoff(2, gp(0), X16, 4);
                self.native_return_imm(4);
            }
            I::SListFlushEmpty => self.slist_flush_empty(&mut slow),
            I::SetLastError => {
                self.a.ldur(4, X16, RSP_, 4);
                self.a.ldr_uoff(8, X17, ST, off::FS_BASE);
                self.a.str_uoff(4, X16, X17, 0x34);
                self.native_return_imm(4);
            }
            I::Mul64 => self.mul64(),
            I::EnterCriticalSection => self.cs_enter(&mut slow, false),
            I::TryEnterCriticalSection => self.cs_enter(&mut slow, true),
            I::LeaveCriticalSection => self.cs_leave(&mut slow),
        }
        let here = self.a.pos();
        for p in slow {
            self.a.fix_bcond(p, here);
        }
        if let Some(f) = nb.f {
            let fv = self.hv(f as usize as u64);
            self.host_imm(X16, HostRel::NativeFn(entry), fv);
            let ctx = self.hv(nb.ctx);
            self.host_imm(X17, HostRel::NativeCtx(entry), ctx);
            self.bl_to(if nb.leaf {
                self.stubs.ncall_leaf
            } else {
                self.stubs.ncall
            });
            if self.carrier {
                // (the stub reloads the record from the state: a nested guest call may have
                // left any kind there)
                self.known = None;
                self.nzcv = None;
            }
            if !nb.leaf {
                // the full stub reloads only what the Apple ABI lets f clobber; EBP lives in a
                // callee-saved register, so a function that changes it through the state (the
                // heap exports' post-prologue bindings pop the frame) needs it reloaded too
                // (the stub stored it before the call: unchanged otherwise)
                self.a.ldr_uoff(8, gp(5), ST, off::GPR + 40);
            }
            self.a.and_imm(false, X16, T0, 0xff);
            let not_ret = self.a.cbz_fwd(false, true, X16);
            self.a.mov(false, gp(0), T1);
            let no_edx = self.a.tbz_fwd(false, T0, 8);
            self.a.lsr_imm(true, gp(2), T1, 32);
            let here = self.a.pos();
            self.a.fix_tbz(no_edx, here);
            self.a.ubfx(true, X17, T0, 16, 16);
            self.a.add_imm(true, X17, X17, 4);
            self.native_return();
            let here = self.a.pos();
            self.a.fix_bcond(not_ret, here);
            self.a
                .cmp_imm(false, X16, super::native::NATIVE_TAIL as u32);
            let decline = self.a.bcond_fwd(Cond::Ne);
            self.a.mov(true, X16, T1);
            self.native_edge();
            let miss = self.table_probe();
            self.a.br(T1);
            let here = self.a.pos();
            self.a.fix_bcond(miss, here);
            self.b_to(self.stubs.indirect);
            let here = self.a.pos();
            self.a.fix_bcond(decline, here);
        }
        let here = self.a.pos();
        for p in body {
            self.a.fix_bcond(p, here);
        }
        self.known = None;
        self.hi_zero = 0;
        self.nzcv = None;
        self.gpr_alias_clear();
    }

    /// [`Tr::native_entry_body`] under cause native (x86-emulator.md 10.46).
    fn native_entry(&mut self, nb: &super::native::NativeBind, entry: u64) {
        let k = self.a.tag(cause::NATIVE);
        self.native_entry_body(nb, entry);
        self.a.untag(k);
    }

    /// Emit one direct native call arm (return address push, `native_entry`, and its decline
    /// fallback via `body_slot`/`call_slot`). When `guarded` is true, the caller already ran
    /// `state_canon()` before the target guard and this arm ends with a branch placeholder on
    /// `done` so it cannot fall through into a following arm or the mismatch fallback.
    fn direct_call_arm(
        &mut self,
        next: u64,
        target: u64,
        nb: &super::native::NativeBind,
        guarded: bool,
        done: &mut Vec<usize>,
    ) {
        let zone = self.x87z;
        self.deps.push(target);
        self.guest_imm(T0, next);
        self.a.stur(4, T0, RSP_, -4);
        self.a.sub_imm(true, RSP_, RSP_, 4);
        // from here the state is the entry's (return address pushed): canonical first
        if !guarded {
            self.state_canon();
        }
        self.bounds.push((self.a.pos() as u32, target));
        self.site_done = Some(Vec::new());
        self.native_entry(nb, target);
        done.extend(self.site_done.take().unwrap_or_default());
        // An x87 zone open across this call (a call the block goes on after, without
        // Config::call_cont) covers the native code only. The paths below run guest code, which
        // expects MXCSR's FPCR and may switch it itself: each leaves the zone before its call
        // and enters it again where the callee returns into this block (a return that misses
        // the ring enters the block at `next` through the dispatcher, outside any zone).
        if zone {
            self.x87_zone(false);
        }
        // decline: continue in the x86 body of the entry's translation when there is one
        // (published in its body slot), so the native code is not tried a second time (a
        // contended lock would pay for it); else the ordinary call (return address already
        // pushed), whose translation runs the native code once more
        let slot = self.jit.body_slot(target);
        let slot = self.hv(slot);
        self.host_imm(X17, HostRel::BodySlot(target), slot);
        self.a.ldr_uoff(8, X16, X17, 0);
        let cold = self.a.cbz_fwd(true, false, X16);
        self.guest_imm(T0, next);
        self.ring_push(0);
        self.a.blr(X16);
        if zone {
            self.cont_word(next);
            self.bounds.push((self.a.pos() as u32, next));
            self.x87_zone(true);
        }
        done.push(self.a.pos());
        self.a.e(0x1400_0000);
        let here = self.a.pos();
        self.a.fix_bcond(cold, here);
        if zone {
            self.bounds.push((here as u32, target));
        }
        let was = self.carried;
        if self.carrier {
            // (NZCV-CARRIER: a call, an edge; the callee returns with the carrier)
            self.carrier_keep(None, None);
        }
        self.guest_imm(T0, next);
        self.ring_push(0);
        self.call_slot(target);
        self.carried = was;
        if zone {
            self.cont_word(next);
            self.bounds.push((self.a.pos() as u32, next));
            self.x87_zone(true);
        }
        if guarded {
            done.push(self.a.pos());
            self.a.e(0x1400_0000);
        }
    }

    /// Direct native call at the call site (native-dlls.md 6.3): the return address is pushed
    /// as for the call, and the bound entry's fast path and T1 call run right here; a return
    /// pops it and continues after the call, with no block transition, ring entry or guest
    /// RET. The block depends on the entry ([`Out::deps`]: dropped when its code is written
    /// or the binding changes), and a call through a slot or register checks up to two guarded
    /// entries before falling back to the ordinary indirect call. A decline (or a fast path's
    /// slow case without T1) makes the ordinary call, whose translation of the entry runs the
    /// native code once more before the x86 body (a decline changes nothing, so this is safe; it
    /// only costs the declined paths a second try). A fault in the native code is reported at
    /// the entry, as for a call that reached it.
    fn direct_call_body(&mut self, addr: u64, i: &Inst, d: DirectSite, cont: bool) {
        let next = addr + i.len as u64;
        let zone = self.x87z;
        debug_assert!(!zone || cont);
        let mut done = Vec::new();
        let use_ic = d.iat.is_some()
            && self.cfg.ic_calls
            && self.cfg.link
            && self.cfg.ic_callinl
            && !self.cfg.single_step
            && ic_site(&i.ops[0]);
        if d.iat.is_some() {
            let v = self.read(&i.ops[0], 4, T0);
            // Canonicalize once after reading the target so a faulting load restarts with exact
            // entry state and every guarded arm and the mismatch fallback see canonical lazy flags.
            self.state_canon();
            let saved = (
                self.known,
                self.nzcv,
                self.nz_cur,
                self.carried,
                self.hi_zero,
                self.gpr_alias,
            );
            // Guard by actual loaded target without touching NZCV or `v`, avoiding re-reads.
            self.a.mov_imm(false, X17, d.target);
            self.a.eor(false, X17, v, X17);
            let mut miss = self.a.cbz_fwd(false, true, X17);
            self.direct_call_arm(next, d.target, &d.nb, true, &mut done);
            if let Some((t2, nb2)) = d.alt {
                let here = self.a.pos();
                self.a.fix_bcond(miss, here);
                (
                    self.known,
                    self.nzcv,
                    self.nz_cur,
                    self.carried,
                    self.hi_zero,
                    self.gpr_alias,
                ) = saved;
                self.bounds.push((here as u32, addr));
                self.a.mov_imm(false, X17, t2);
                self.a.eor(false, X17, v, X17);
                miss = self.a.cbz_fwd(false, true, X17);
                self.direct_call_arm(next, t2, &nb2, true, &mut done);
            }
            let here = self.a.pos();
            self.a.fix_bcond(miss, here);
            (
                self.known,
                self.nzcv,
                self.nz_cur,
                self.carried,
                self.hi_zero,
                self.gpr_alias,
            ) = saved;
            self.bounds.push((here as u32, addr));
            if zone {
                self.x87_zone(false);
            }
            self.indirect_call_through(next, v, use_ic);
            if zone {
                self.cont_word(next);
                self.bounds.push((self.a.pos() as u32, next));
                self.x87_zone(true);
            }
        } else {
            self.direct_call_arm(next, d.target, &d.nb, false, &mut done);
        }
        let here = self.a.pos();
        for p in done {
            self.a.patch(p, a64::b_word(p, here));
        }
        self.bounds.push((here as u32, next));
        if cont {
            if !zone && (self.cfg.call_cont || use_ic) {
                self.cont_word(next);
            }
            self.known = None;
            self.fop_stale = false;
            self.nzcv_live_from = None;
            self.hi_zero = 0;
            self.nzcv = None;
            self.gpr_alias_clear();
            if self.carrier {
                // (NZCV-CARRIER: every path joins with the carrier, as a call's return)
                self.carrier_save();
            }
            return;
        }
        // (NZCV-CARRIER: every path reaches the slot with the carrier)
        self.carried |= self.carrier;
        self.slot(next);
        self.known = None;
        self.fop_stale = false;
        self.nzcv_live_from = None;
        self.hi_zero = 0;
        self.nzcv = None;
        self.gpr_alias_clear();
    }

    /// [`Tr::direct_call_body`] under cause native (x86-emulator.md 10.46).
    fn direct_call(&mut self, addr: u64, i: &Inst, d: DirectSite, cont: bool) {
        let k = self.a.tag(cause::NATIVE);
        self.direct_call_body(addr, i, d, cont);
        self.a.untag(k);
    }

    /// The ordinary call of a direct call site whose target is not one of the guarded entries now
    /// (a slot or register holding something else): push the return address and the ring entry and
    /// call through an inline cache (when enabled) or the table (a miss goes to the indirect
    /// stub); the callee returns to the code after this. Uses the already-loaded target in `v`
    /// without re-reading memory.
    fn indirect_call_through_body(&mut self, next: u64, v: R, use_ic: bool) {
        self.a.mov(false, X16, v);
        self.guest_imm(T0, next);
        self.a.stur(4, T0, RSP_, -4);
        self.a.sub_imm(true, RSP_, RSP_, 4);
        // (NZCV-CARRIER: a call, an edge; the callee returns with the carrier)
        self.native_edge();
        if use_ic {
            let (ldr, miss) = self.ic_check();
            self.ring_push(0);
            let slot = self.ic_slot(true);
            let join = self.a.pos();
            self.ics.push(IcSite {
                ldr,
                miss,
                slot,
                join: Some(join),
            });
        } else {
            self.ring_push(self.probe_words());
            let miss = self.table_probe();
            self.a.blr(T1);
            let join = self.a.pos();
            self.ind_miss.push((miss, join));
        }
    }

    /// Where a guest call at `addr` returns: the block's code goes on at the ring entry's
    /// continuation when the call is not the block's last instruction (`Config::call_cont`,
    /// x86-emulator.md 10.47; the callee leaves flags, upper halves and NZCV of its own), else a
    /// link to the block at `next`.
    fn call_return(&mut self, addr: u64, next: u64) {
        if !self.cfg.call_cont || self.at_end(addr) && !self.rg.is_some_and(|r| r.goes_on) {
            // (NZCV-CARRIER: the callee's return lands on this slot with the carrier)
            self.carried |= self.carrier;
            return self.slot(next);
        }
        self.cont_word(next);
        self.known = None;
        self.fop_stale = false;
        self.nzcv_live_from = None;
        self.hi_zero = 0;
        self.nzcv = None;
        self.gpr_alias_clear();
        if self.carrier {
            // (the callee's return lands here with the carrier, as at a block entry)
            self.carrier_save();
        }
    }

    /// The first word of a call continuation (Config::call_cont), where the callee's return
    /// lands: a NOP while the block lives, a branch to the continuation's exit once it is
    /// dropped ([`Out::conts`]).
    fn cont_word(&mut self, next: u64) {
        debug_assert!(
            !self.cfg.shuf_single || self.xjoin.binary_search(&next).is_ok(),
            "call continuation {next:#x} is no XMM copy join (Tr::xjoin)"
        );
        self.conts.push((self.a.pos(), next));
        self.a.e(a64::NOP);
    }

    /// [`Tr::indirect_call_through_body`] under cause indirect (x86-emulator.md 10.46).
    fn indirect_call_through(&mut self, next: u64, v: R, use_ic: bool) {
        let k = self.a.tag(cause::INDIRECT);
        self.indirect_call_through_body(next, v, use_ic);
        self.a.untag(k);
    }

    /// Return to the guest caller popping the return address and `pop` argument bytes.
    fn native_return_imm_body(&mut self, pop: u32) {
        self.a.movz(false, X17, pop + 4, 0);
        self.native_return();
    }

    /// [`Tr::native_return_imm_body`] under cause native (x86-emulator.md 10.46).
    fn native_return_imm(&mut self, pop: u32) {
        let k = self.a.tag(cause::NATIVE);
        self.native_return_imm_body(pop);
        self.a.untag(k);
    }

    /// Return to the guest caller, X17 = bytes to pop (return address included); predicted
    /// through the return ring like RET.
    fn native_return_body(&mut self) {
        if self.site_done.is_some() {
            // direct call: pop the return address pushed at the call site and continue after
            // the call (no ring entry was made, so none is taken)
            self.a.add(true, RSP_, RSP_, X17);
            self.native_edge();
            if let Some(done) = self.site_done.as_mut() {
                done.push(self.a.pos());
            }
            self.a.e(0x1400_0000);
            return;
        }
        self.a.ldur(4, X16, RSP_, 0);
        self.a.add(true, RSP_, RSP_, X17);
        self.native_edge();
        self.ring_pop();
        let miss = if self.carrier {
            // (NZCV-CARRIER: transfer code leaves NZCV alone)
            self.a.eor(true, X17, T0, X16);
            self.a.cbz_fwd(true, true, X17)
        } else {
            self.a.cmp(true, T0, X16);
            self.a.bcond_fwd(Cond::Ne)
        };
        self.a.ret_reg(T1);
        let m = self.a.pos();
        self.a.fix_bcond(miss, m);
        self.b_to(self.stubs.indirect);
    }

    /// NZCV-CARRIER: a native path's edge (a return, the tail call, a direct call site's join,
    /// which its other paths reach with the carrier too): the flags into the carrier, the
    /// translation's state kept for the paths that go on. X16, T0 and T1 kept.
    fn native_edge(&mut self) {
        if !self.carrier {
            return;
        }
        let was = self.carried;
        self.carrier_keep(None, None);
        self.carried = was;
    }

    /// [`Tr::native_return_body`] under cause native (x86-emulator.md 10.46).
    fn native_return(&mut self) {
        let k = self.a.tag(cause::NATIVE);
        self.native_return_body();
        self.a.untag(k);
    }

    /// [`Intrinsic::Mul64`](super::native::Intrinsic::Mul64): a = [esp+4] | [esp+8] << 32,
    /// b = [esp+12] | [esp+16] << 32 at the entry. EAX:EDX from one UMULL of the low halves plus
    /// the two cross products, ECX = b_lo * a_hi (the body's `imul ecx`) and the lazy flags of
    /// its last `add edx, esi` (edx so far + a_lo * b_hi); ESI is the body's own (pushed and
    /// popped). Every load comes before the first register write, so a fault reports the entry
    /// with nothing changed.
    fn mul64(&mut self) {
        let (alo, blo, ahi, bhi) = (X16, X17, T0, T1);
        self.a.ldur(4, alo, RSP_, 4);
        self.a.ldur(4, blo, RSP_, 12);
        self.a.ldur(4, ahi, RSP_, 8);
        self.a.ldur(4, bhi, RSP_, 16);
        self.a.mul(false, ahi, blo, ahi);
        self.a.mul(false, bhi, alo, bhi);
        self.a.umull(alo, alo, blo);
        self.a.lsr_imm(true, blo, alo, 32);
        self.a.add_lsl(false, blo, blo, ahi, 0);
        self.a.add_lsl(false, gp(reg::RDX as u8), blo, bhi, 0);
        self.a.mov(false, gp(reg::RAX as u8), alo);
        self.a.mov(false, gp(reg::RCX as u8), ahi);
        self.set_flags(fl::ARITH, ADD, 4, gp(reg::RDX as u8), blo, Src::R(bhi));
        self.native_return_imm(0);
    }

    /// `TlsGetValue(i)` / `TlsSetValue(i, v)` on the 32-bit TEB (winternl.h): i < 64 the
    /// TlsSlots array at +0xe10, 64 <= i < 1088 the TlsExpansionSlots array its pointer at
    /// +0xf94 names (none yet: the slow path, whose x86 code answers or allocates it); a get
    /// clears LastErrorValue (+0x34) as the Win32 reference documents, a set returns TRUE and
    /// leaves it. An invalid index takes the slow path (ERROR_INVALID_PARAMETER there).
    fn teb_tls(&mut self, set: bool, slow: &mut Vec<usize>) {
        self.a.ldur(4, X16, RSP_, 4);
        if set {
            self.a.ldur(4, T0, RSP_, 8);
        }
        self.a.ldr_uoff(8, X17, ST, off::FS_BASE);
        self.a.cmp_imm(false, X16, 64);
        let exp = self.a.bcond_fwd(Cond::Hs);
        // TlsSlots[i]
        self.a.add_lsl(true, T1, X17, X16, 2);
        let pop = if set { 8 } else { 4 };
        let done = |t: &mut Self| {
            if set {
                t.a.movz(false, gp(0), 1, 0);
            } else {
                t.a.str_uoff(4, ZR, X17, 0x34);
            }
            t.native_return_imm(pop);
        };
        if set {
            self.a.str_uoff(4, T0, T1, 0xe10);
        } else {
            self.a.ldr_uoff(4, gp(0), T1, 0xe10);
        }
        done(self);
        let here = self.a.pos();
        self.a.fix_bcond(exp, here);
        // TlsExpansionSlots[i - 64]
        self.a.sub_imm(false, X16, X16, 64);
        self.a.cmp_imm(false, X16, 1024);
        slow.push(self.a.bcond_fwd(Cond::Hs));
        self.a.ldr_uoff(4, T1, X17, 0xf94);
        slow.push(self.a.cbz_fwd(false, false, T1));
        self.a.add_lsl(true, T1, T1, X16, 2);
        if set {
            self.a.str_uoff(4, T0, T1, 0);
        } else {
            self.a.ldr_uoff(4, gp(0), T1, 0);
        }
        done(self);
    }

    /// `RtlInterlockedFlushSList(header)` (pop 4): empty-list fast path matching
    /// `nkbase::slist_flush` (8-byte aligned header >= 64 KiB, 64-bit acquire load whose low
    /// 32-bit first-entry pointer is 0 -> returns NULL). Non-empty or invalid headers take T1.
    fn slist_flush_empty(&mut self, slow: &mut Vec<usize>) {
        self.a.ldur(4, X16, RSP_, 4);
        self.a.lsr_imm(false, X17, X16, 16);
        slow.push(self.a.cbz_fwd(false, false, X17));
        let ok = self.a.tst_imm(false, X16, 7);
        debug_assert!(ok);
        slow.push(self.a.bcond_fwd(Cond::Ne));
        self.a.ldar(8, X17, X16);
        slow.push(self.a.cbz_fwd(false, true, X17));
        self.a.movz(false, gp(0), 0, 0);
        self.native_return_imm(4);
    }

    /// `memset(d, c, n)` for n <= 64 (short overlapping stores) and 65..=256 (32-byte `stp`
    /// loop + overlapping 32-byte tail, guarded against `< 64 KiB`, 32-bit wrap and 4 KiB page
    /// crossing); `> 256` or rejected medium ranges take the slow path (T1).
    fn crt_memset(&mut self, slow: &mut Vec<usize>) {
        self.a.ldur(4, X16, RSP_, 4);
        self.a.ldur(4, X17, RSP_, 8);
        self.a.ldur(4, T0, RSP_, 12);
        self.a.cmp_imm(false, T0, 64);
        let gt64 = self.a.bcond_fwd(Cond::Hi);
        let mut done = vec![self.a.cbz_fwd(false, false, T0)];
        let ok = self.a.and_imm(false, X17, X17, 0xff);
        debug_assert!(ok);
        self.a.mov_imm(true, T1, 0x0101_0101_0101_0101);
        self.a.mul(true, X17, X17, T1);
        self.a.add(true, AD, X16, T0); // end
        self.a.cmp_imm(false, T0, 8);
        let small = self.a.bcond_fwd(Cond::Lo);
        self.a.cmp_imm(false, T0, 16);
        let gt16 = self.a.bcond_fwd(Cond::Hi);
        self.a.str_uoff(8, X17, X16, 0);
        self.a.stur(8, X17, AD, -8);
        done.push(self.a.bcond_fwd(Cond::Al));
        let here = self.a.pos();
        self.a.fix_bcond(gt16, here);
        self.a.stp(X17, X17, X16, 0);
        self.a.sub_imm(true, T2, AD, 16);
        self.a.stp(X17, X17, T2, 0);
        self.a.cmp_imm(false, T0, 32);
        done.push(self.a.bcond_fwd(Cond::Ls));
        self.a.stp(X17, X17, X16, 16);
        self.a.sub_imm(true, T2, AD, 32);
        self.a.stp(X17, X17, T2, 0);
        done.push(self.a.bcond_fwd(Cond::Al));
        let here = self.a.pos();
        self.a.fix_bcond(small, here);
        self.a.cmp_imm(false, T0, 4);
        let lt4 = self.a.bcond_fwd(Cond::Lo);
        self.a.str_uoff(4, X17, X16, 0);
        self.a.stur(4, X17, AD, -4);
        done.push(self.a.bcond_fwd(Cond::Al));
        let here = self.a.pos();
        self.a.fix_bcond(lt4, here);
        // 1..3 bytes: the first, the last and the middle one (n / 2)
        self.a.lsr_imm(false, T2, T0, 1);
        self.a.str_uoff(1, X17, X16, 0);
        self.a.stur(1, X17, AD, -1);
        self.a.str_reg(1, X17, X16, T2, false);
        done.push(self.a.bcond_fwd(Cond::Al));
        // medium 65..=256: 32-byte stp pairs forward + overlapping 32-byte tail
        let here = self.a.pos();
        self.a.fix_bcond(gt64, here);
        self.a.cmp_imm(false, T0, 256);
        slow.push(self.a.bcond_fwd(Cond::Hi));
        self.a.lsr_imm(false, T1, X16, 16);
        slow.push(self.a.cbz_fwd(false, false, T1));
        self.a.adds(false, AD, X16, T0);
        slow.push(self.a.bcond_fwd(Cond::Hs));
        self.a.sub_imm(false, T1, AD, 1);
        self.a.eor(false, T1, T1, X16);
        self.a.lsr_imm(false, T1, T1, 12);
        slow.push(self.a.cbz_fwd(false, true, T1));
        let ok = self.a.and_imm(false, X17, X17, 0xff);
        debug_assert!(ok);
        self.a.mov_imm(true, T1, 0x0101_0101_0101_0101);
        self.a.mul(true, X17, X17, T1);
        self.a.mov(true, T1, X16);
        self.a.sub_imm(true, T2, AD, 32);
        let lp = self.a.pos();
        self.a.stp(X17, X17, T1, 0);
        self.a.stp(X17, X17, T1, 16);
        self.a.add_imm(true, T1, T1, 32);
        self.a.cmp(true, T1, T2);
        let from = self.a.pos();
        self.a.bcond(Cond::Lo, from, lp);
        self.a.stp(X17, X17, T2, 0);
        self.a.stp(X17, X17, T2, 16);
        let here = self.a.pos();
        for p in done {
            self.a.fix_bcond(p, here);
        }
        self.a.mov(false, gp(0), X16);
        self.native_return_imm(0);
    }

    /// `memcmp(a, b, n)` for `n == 0` (-> 0, no pointer reads) and `1..=16` (exact unsigned
    /// byte-ordered `-1/0/1`, validating `>= 64 KiB` and no 32-bit wrap before reading);
    /// `n > 16` or invalid ranges take the slow path (T1). Ranges that straddle a 4 KiB page
    /// boundary (or `n < 4`) use an in-order byte loop with immediate exit on mismatch so no
    /// multi-byte load crosses into an inaccessible page.
    fn crt_memcmp(&mut self, slow: &mut Vec<usize>) {
        self.a.ldur(4, T2, RSP_, 12);
        let mut ret0 = vec![self.a.cbz_fwd(false, false, T2)];
        self.a.cmp_imm(false, T2, 16);
        slow.push(self.a.bcond_fwd(Cond::Hi));
        self.a.ldur(4, X16, RSP_, 4);
        self.a.ldur(4, X17, RSP_, 8);
        self.a.lsr_imm(false, T0, X16, 16);
        slow.push(self.a.cbz_fwd(false, false, T0));
        self.a.lsr_imm(false, T0, X17, 16);
        slow.push(self.a.cbz_fwd(false, false, T0));
        self.a.adds(false, T0, X16, T2);
        slow.push(self.a.bcond_fwd(Cond::Hs));
        self.a.adds(false, T1, X17, T2);
        slow.push(self.a.bcond_fwd(Cond::Hs));
        // if either [a, a+n) or [b, b+n) crosses a 4 KiB boundary, compare strictly byte by byte
        self.a.sub_imm(false, T0, T0, 1);
        self.a.eor(false, T0, T0, X16);
        self.a.sub_imm(false, T1, T1, 1);
        self.a.eor(false, T1, T1, X17);
        self.a.orr(false, T0, T0, T1);
        self.a.lsr_imm(false, T0, T0, 12);
        let mut byte_loop = vec![self.a.cbz_fwd(false, true, T0)];
        let mut diff = Vec::new();
        self.a.cmp_imm(false, T2, 8);
        let lt8 = self.a.bcond_fwd(Cond::Lo);
        // 8..=16 bytes within a single 4 KiB page per operand: first 8 bytes, then last 8 bytes
        self.a.ldr_uoff(8, T0, X16, 0);
        self.a.ldr_uoff(8, T1, X17, 0);
        self.a.cmp(true, T0, T1);
        diff.push(self.a.bcond_fwd(Cond::Ne));
        self.a.cmp_imm(false, T2, 8);
        ret0.push(self.a.bcond_fwd(Cond::Eq));
        self.a.sub_imm(true, AD, T2, 8);
        self.a.ldr_reg(8, T0, X16, AD, false);
        self.a.ldr_reg(8, T1, X17, AD, false);
        self.a.cmp(true, T0, T1);
        diff.push(self.a.bcond_fwd(Cond::Ne));
        ret0.push(self.a.bcond_fwd(Cond::Al));
        let here = self.a.pos();
        self.a.fix_bcond(lt8, here);
        self.a.cmp_imm(false, T2, 4);
        byte_loop.push(self.a.bcond_fwd(Cond::Lo));
        // 4..=7 bytes within a single 4 KiB page per operand: first 4 bytes, then last 4 bytes
        self.a.ldr_uoff(4, T0, X16, 0);
        self.a.ldr_uoff(4, T1, X17, 0);
        self.a.cmp(false, T0, T1);
        diff.push(self.a.bcond_fwd(Cond::Ne));
        self.a.cmp_imm(false, T2, 4);
        ret0.push(self.a.bcond_fwd(Cond::Eq));
        self.a.sub_imm(true, AD, T2, 4);
        self.a.ldr_reg(4, T0, X16, AD, false);
        self.a.ldr_reg(4, T1, X17, AD, false);
        self.a.cmp(false, T0, T1);
        diff.push(self.a.bcond_fwd(Cond::Ne));
        ret0.push(self.a.bcond_fwd(Cond::Al));
        // 1..=3 bytes or any 4 KiB page-straddling 1..=16 range: strict in-order byte loop
        let here = self.a.pos();
        for p in byte_loop {
            self.a.fix_bcond(p, here);
        }
        let lp = self.a.pos();
        self.a.ldr_post_sized(1, T0, X16, 1);
        self.a.ldr_post_sized(1, T1, X17, 1);
        self.a.cmp(false, T0, T1);
        diff.push(self.a.bcond_fwd(Cond::Ne));
        self.a.subs_imm(false, T2, T2, 1);
        let from = self.a.pos();
        self.a.bcond(Cond::Ne, from, lp);
        let here = self.a.pos();
        for p in ret0 {
            self.a.fix_bcond(p, here);
        }
        self.a.movz(false, gp(0), 0, 0);
        self.native_return_imm(0);
        // mismatch: 64-bit byte-swap puts byte 0 in bits 63..56 (1/4-byte loads zero-extend)
        let here = self.a.pos();
        for d in diff {
            self.a.fix_bcond(d, here);
        }
        self.a.rev(true, T0, T0);
        self.a.rev(true, T1, T1);
        self.a.cmp(true, T0, T1);
        self.a.movn(false, X16, 0, 0);
        self.a.movz(false, X17, 1, 0);
        self.a.csel(false, gp(0), X17, X16, Cond::Hi);
        self.native_return_imm(0);
    }

    /// `memchr(s, c, n)` for `n == 0` (-> NULL, no pointer reads) and `1..=8` (byte-ordered
    /// early exit, validating `>= 64 KiB` and no 32-bit wrap before reading); `n > 8` or invalid
    /// ranges take the slow path (T1 or x86 body).
    fn crt_memchr(&mut self, slow: &mut Vec<usize>) {
        self.a.ldur(4, T2, RSP_, 12);
        let mut not_found = vec![self.a.cbz_fwd(false, false, T2)];
        self.a.cmp_imm(false, T2, 8);
        slow.push(self.a.bcond_fwd(Cond::Hi));
        self.a.ldur(4, X16, RSP_, 4);
        self.a.lsr_imm(false, T0, X16, 16);
        slow.push(self.a.cbz_fwd(false, false, T0));
        self.a.cmn(false, X16, T2);
        slow.push(self.a.bcond_fwd(Cond::Hs));
        self.a.ldur(4, X17, RSP_, 8);
        let ok = self.a.and_imm(false, X17, X17, 0xff);
        debug_assert!(ok);
        let mut found = Vec::with_capacity(8);
        for k in 0..8u32 {
            if k > 0 {
                self.a.cmp_imm(false, T2, k);
                not_found.push(self.a.bcond_fwd(Cond::Eq));
            }
            self.a.ldr_uoff(1, T0, X16, k);
            self.a.cmp(false, T0, X17);
            found.push((k, self.a.bcond_fwd(Cond::Eq)));
        }
        let here = self.a.pos();
        for p in not_found {
            self.a.fix_bcond(p, here);
        }
        self.a.movz(false, gp(0), 0, 0);
        self.native_return_imm(0);
        let mut to_ret = Vec::with_capacity(7);
        for (k, f) in found {
            let here = self.a.pos();
            self.a.fix_bcond(f, here);
            if k > 0 {
                self.a.add_imm(false, X16, X16, k);
            }
            if k < 7 {
                to_ret.push(self.a.bcond_fwd(Cond::Al));
            }
        }
        let here = self.a.pos();
        for t in to_ret {
            self.a.fix_bcond(t, here);
        }
        self.a.mov(false, gp(0), X16);
        self.native_return_imm(0);
    }

    /// `wcslen(s)` up to [`WCS_INLINE_MAX`] code units with unrolled per-unit `ldrh` (no
    /// overread past NUL); `< 64 KiB`, near-4 GiB wrap or longer strings take T1.
    fn crt_wcslen(&mut self, slow: &mut Vec<usize>) {
        self.a.ldur(4, X16, RSP_, 4);
        self.a.lsr_imm(false, T0, X16, 16);
        slow.push(self.a.cbz_fwd(false, false, T0));
        self.a.adds_imm(false, ZR, X16, WCS_INLINE_MAX * 2);
        slow.push(self.a.bcond_fwd(Cond::Hs));
        self.a.movz(false, T2, 0, 0);
        self.a.mov(true, AD, X16);
        let lp = self.a.pos();
        let mut hit = Vec::with_capacity(WCS_UNROLL as usize);
        for k in 0..WCS_UNROLL {
            self.a.ldr_uoff(2, T0, AD, k * 2);
            hit.push((k, self.a.cbz_fwd(false, false, T0)));
        }
        self.a.add_imm(true, AD, AD, WCS_UNROLL * 2);
        self.a.add_imm(false, T2, T2, WCS_UNROLL);
        self.a.cmp_imm(false, T2, WCS_INLINE_MAX);
        slow.push(self.a.bcond_fwd(Cond::Hs));
        let from = self.a.pos();
        self.a.b(from, lp);
        let mut out = Vec::with_capacity(WCS_UNROLL as usize - 1);
        for (k, h) in hit {
            let here = self.a.pos();
            self.a.fix_bcond(h, here);
            if k > 0 {
                self.a.add_imm(false, T2, T2, k);
            }
            if k + 1 < WCS_UNROLL {
                out.push(self.a.bcond_fwd(Cond::Al));
            }
        }
        let here = self.a.pos();
        for o in out {
            self.a.fix_bcond(o, here);
        }
        self.a.mov(false, gp(0), T2);
        self.native_return_imm(0);
    }

    /// `wcscmp(a, b)` up to [`WCS_INLINE_MAX`] code units with unrolled per-unit `ldrh` (no
    /// overread past NUL or mismatch): unit difference (`diff_ret`: ntdll) or `-1/0/1` (CRTs).
    /// `< 64 KiB`, near-4 GiB wrap or longer equal prefixes take T1.
    fn crt_wcscmp(&mut self, diff_ret: bool, slow: &mut Vec<usize>) {
        self.a.ldur(4, X16, RSP_, 4);
        self.a.ldur(4, X17, RSP_, 8);
        self.a.lsr_imm(false, T0, X16, 16);
        slow.push(self.a.cbz_fwd(false, false, T0));
        self.a.lsr_imm(false, T0, X17, 16);
        slow.push(self.a.cbz_fwd(false, false, T0));
        self.a.adds_imm(false, ZR, X16, WCS_INLINE_MAX * 2);
        slow.push(self.a.bcond_fwd(Cond::Hs));
        self.a.adds_imm(false, ZR, X17, WCS_INLINE_MAX * 2);
        slow.push(self.a.bcond_fwd(Cond::Hs));
        self.a.movz(false, T2, 0, 0);
        let lp = self.a.pos();
        let mut diff = Vec::with_capacity(WCS_UNROLL as usize);
        let mut equal = Vec::with_capacity(WCS_UNROLL as usize);
        for k in 0..WCS_UNROLL {
            self.a.ldr_uoff(2, T0, X16, k * 2);
            self.a.ldr_uoff(2, T1, X17, k * 2);
            self.a.cmp(false, T0, T1);
            diff.push(self.a.bcond_fwd(Cond::Ne));
            equal.push(self.a.cbz_fwd(false, false, T0));
        }
        self.a.add_imm(true, X16, X16, WCS_UNROLL * 2);
        self.a.add_imm(true, X17, X17, WCS_UNROLL * 2);
        self.a.add_imm(false, T2, T2, WCS_UNROLL);
        self.a.cmp_imm(false, T2, WCS_INLINE_MAX);
        slow.push(self.a.bcond_fwd(Cond::Hs));
        let from = self.a.pos();
        self.a.b(from, lp);
        let here = self.a.pos();
        for d in diff {
            self.a.fix_bcond(d, here);
        }
        if diff_ret {
            self.a.sub(false, gp(0), T0, T1);
        } else {
            self.a.movn(false, X16, 0, 0);
            self.a.movz(false, X17, 1, 0);
            self.a.csel(false, gp(0), X17, X16, Cond::Hi);
        }
        self.native_return_imm(0);
        let here = self.a.pos();
        for e in equal {
            self.a.fix_bcond(e, here);
        }
        self.a.movz(false, gp(0), 0, 0);
        self.native_return_imm(0);
    }

    /// `_wcsnicmp(a, b, n)`: `n == 0` returns 0 without reading pointers; up to
    /// [`WCS_INLINE_MAX`] ASCII code units folding `A-Z` to `a-z` and returning the lowered unit
    /// difference. Any non-ASCII unit (`>= 0x80`), longer equal prefix (`n > WCS_INLINE_MAX`),
    /// `< 64 KiB` or near-4 GiB wrap declines to T1.
    fn crt_wcsnicmp(&mut self, slow: &mut Vec<usize>) {
        self.a.ldur(4, T2, RSP_, 12);
        let mut ret0 = vec![self.a.cbz_fwd(false, false, T2)];
        self.a.ldur(4, X16, RSP_, 4);
        self.a.ldur(4, X17, RSP_, 8);
        self.a.lsr_imm(false, T0, X16, 16);
        slow.push(self.a.cbz_fwd(false, false, T0));
        self.a.lsr_imm(false, T0, X17, 16);
        slow.push(self.a.cbz_fwd(false, false, T0));
        self.a.adds_imm(false, ZR, X16, WCS_INLINE_MAX * 2);
        slow.push(self.a.bcond_fwd(Cond::Hs));
        self.a.adds_imm(false, ZR, X17, WCS_INLINE_MAX * 2);
        slow.push(self.a.bcond_fwd(Cond::Hs));
        self.a.movz(false, AD, WCS_INLINE_MAX, 0);
        self.a.cmp(false, T2, AD);
        self.a.csel(false, T2, AD, T2, Cond::Hi);
        let lp = self.a.pos();
        self.a.ldr_post_sized(2, T0, X16, 2);
        self.a.ldr_post_sized(2, T1, X17, 2);
        self.a.orr(false, AD, T0, T1);
        self.a.cmp_imm(false, AD, 0x80);
        slow.push(self.a.bcond_fwd(Cond::Hs));
        self.a.sub_imm(false, AD, T0, b'A' as u32);
        self.a.cmp_imm(false, AD, 25);
        self.a.add_imm(false, AD, T0, 0x20);
        self.a.csel(false, T0, AD, T0, Cond::Ls);
        self.a.sub_imm(false, AD, T1, b'A' as u32);
        self.a.cmp_imm(false, AD, 25);
        self.a.add_imm(false, AD, T1, 0x20);
        self.a.csel(false, T1, AD, T1, Cond::Ls);
        self.a.subs(false, AD, T0, T1);
        let diff = self.a.bcond_fwd(Cond::Ne);
        ret0.push(self.a.cbz_fwd(false, false, T0));
        self.a.subs_imm(false, T2, T2, 1);
        let from = self.a.pos();
        self.a.bcond(Cond::Ne, from, lp);
        self.a.ldur(4, T2, RSP_, 12);
        self.a.cmp_imm(false, T2, WCS_INLINE_MAX);
        slow.push(self.a.bcond_fwd(Cond::Hi));
        let here = self.a.pos();
        for p in ret0 {
            self.a.fix_bcond(p, here);
        }
        self.a.movz(false, gp(0), 0, 0);
        self.native_return_imm(0);
        let here = self.a.pos();
        self.a.fix_bcond(diff, here);
        self.a.mov(false, gp(0), AD);
        self.native_return_imm(0);
    }

    /// `memcpy` / `memmove(d, s, n)` for n <= 64: every byte loaded (the first and last 8/16/32
    /// bytes, overlapping) before the first store.
    fn crt_memmove(&mut self, slow: &mut Vec<usize>) {
        const X2: R = 2;
        const X3: R = 3;
        const X4: R = 4;
        const X5: R = 5;
        // x19-x22 hold guest R12-R15, which i386 code does not have: scratch here
        const X21: R = 21;
        const X22: R = 22;
        self.a.ldur(4, X16, RSP_, 4);
        self.a.ldur(4, X17, RSP_, 8);
        self.a.ldur(4, T0, RSP_, 12);
        self.a.cmp_imm(false, T0, 64);
        slow.push(self.a.bcond_fwd(Cond::Hi));
        let mut done = vec![self.a.cbz_fwd(false, false, T0)];
        self.a.add(true, AD, X17, T0); // source end
        self.a.add(true, X2, X16, T0); // destination end
        self.a.cmp_imm(false, T0, 8);
        let small = self.a.bcond_fwd(Cond::Lo);
        self.a.cmp_imm(false, T0, 16);
        let gt16 = self.a.bcond_fwd(Cond::Hi);
        self.a.ldr_uoff(8, T1, X17, 0);
        self.a.ldur(8, T2, AD, -8);
        self.a.str_uoff(8, T1, X16, 0);
        self.a.stur(8, T2, X2, -8);
        done.push(self.a.bcond_fwd(Cond::Al));
        let here = self.a.pos();
        self.a.fix_bcond(gt16, here);
        self.a.cmp_imm(false, T0, 32);
        let gt32 = self.a.bcond_fwd(Cond::Hi);
        self.a.sub_imm(true, AD, AD, 16);
        self.a.ldp(T1, T2, X17, 0);
        self.a.ldp(X3, X4, AD, 0);
        self.a.stp(T1, T2, X16, 0);
        self.a.sub_imm(true, X2, X2, 16);
        self.a.stp(X3, X4, X2, 0);
        done.push(self.a.bcond_fwd(Cond::Al));
        let here = self.a.pos();
        self.a.fix_bcond(gt32, here);
        self.a.sub_imm(true, AD, AD, 32);
        self.a.ldp(T1, T2, X17, 0);
        self.a.ldp(X3, X4, X17, 16);
        self.a.ldp(X5, X21, AD, 0);
        self.a.ldp(X22, X17, AD, 16);
        self.a.stp(T1, T2, X16, 0);
        self.a.stp(X3, X4, X16, 16);
        self.a.sub_imm(true, X2, X2, 32);
        self.a.stp(X5, X21, X2, 0);
        self.a.stp(X22, X17, X2, 16);
        done.push(self.a.bcond_fwd(Cond::Al));
        let here = self.a.pos();
        self.a.fix_bcond(small, here);
        self.a.cmp_imm(false, T0, 4);
        let lt4 = self.a.bcond_fwd(Cond::Lo);
        self.a.ldr_uoff(4, T1, X17, 0);
        self.a.ldur(4, T2, AD, -4);
        self.a.str_uoff(4, T1, X16, 0);
        self.a.stur(4, T2, X2, -4);
        done.push(self.a.bcond_fwd(Cond::Al));
        let here = self.a.pos();
        self.a.fix_bcond(lt4, here);
        // 1..3 bytes: first, last, middle (n / 2)
        self.a.lsr_imm(false, X3, T0, 1);
        self.a.ldr_uoff(1, T1, X17, 0);
        self.a.ldur(1, T2, AD, -1);
        self.a.ldr_reg(1, X4, X17, X3, false);
        self.a.str_uoff(1, T1, X16, 0);
        self.a.stur(1, T2, X2, -1);
        self.a.str_reg(1, X4, X16, X3, false);
        let here = self.a.pos();
        for p in done {
            self.a.fix_bcond(p, here);
        }
        self.a.mov(false, gp(0), X16);
        self.native_return_imm(0);
    }

    /// `strlen(s)`: bytes up to an 8-byte boundary, then aligned words (an aligned 8-byte read
    /// never crosses a page) tested for a zero byte with the classic (w - 0x01..) & ~w &
    /// 0x80.. trick. A fault re-runs the x86 strlen, which faults where x86 would.
    /// strcmp byte by byte (the bytes x86's code would read, no further): -1/0/1 by the first
    /// differing unsigned byte. The call is most of the cost for short inputs (native heap/CRT
    /// lane: its T1 loses 1-3 ns on them); a byte loop also beats the emulated one on long ones.
    fn crt_strcmp(&mut self, slow: &mut Vec<usize>) {
        self.a.ldur(4, X16, RSP_, 4);
        self.a.ldur(4, X17, RSP_, 8);
        self.a.movz(false, T2, 0, 0);
        // 8 bytes per round, unrolled (the bound is checked once per round)
        let lp = self.a.pos();
        let mut diff = Vec::new();
        let mut equal = Vec::new();
        for k in 0..CRT_UNROLL {
            self.a.ldr_uoff(1, T0, X16, k);
            self.a.ldr_uoff(1, T1, X17, k);
            self.a.cmp(false, T0, T1);
            diff.push(self.a.bcond_fwd(Cond::Ne));
            equal.push(self.a.cbz_fwd(false, false, T0));
        }
        self.a.add_imm(true, X16, X16, CRT_UNROLL);
        self.a.add_imm(true, X17, X17, CRT_UNROLL);
        // longer inputs: the bound export's T1 from the start (reads only so far)
        if self.crt_t1 {
            self.a.add_imm(false, T2, T2, CRT_UNROLL);
            self.crt_bound(T2, slow);
        }
        let p = self.a.pos();
        self.a.b(p, lp);
        let here = self.a.pos();
        for d in diff {
            self.a.fix_bcond(d, here);
        }
        self.a.movn(false, X16, 0, 0);
        self.a.movz(false, X17, 1, 0);
        self.a.csel(false, gp(0), X17, X16, Cond::Hi);
        self.native_return_imm(0);
        let here = self.a.pos();
        for e in equal {
            self.a.fix_bcond(e, here);
        }
        self.a.movz(false, gp(0), 0, 0);
        self.native_return_imm(0);
    }

    /// strchr / strrchr (`last`) byte by byte to the char (strchr) or the terminator; the
    /// terminator matches c = 0. Unrolled 8 bytes per round.
    fn crt_strchr(&mut self, last: bool, slow: &mut Vec<usize>) {
        self.a.ldur(4, X16, RSP_, 4);
        self.a.ldur(4, X17, RSP_, 8);
        self.a.and_imm(false, X17, X17, 0xff);
        self.a.movz(false, AD, 0, 0);
        self.a.movz(false, T2, 0, 0);
        let lp = self.a.pos();
        let mut found = Vec::new();
        let mut end = Vec::new();
        for k in 0..CRT_UNROLL {
            self.a.ldr_uoff(1, T0, X16, k);
            self.a.cmp(false, T0, X17);
            if last {
                self.a.add_imm(true, T1, X16, k);
                self.a.csel(false, AD, T1, AD, Cond::Eq);
            } else {
                found.push((k, self.a.bcond_fwd(Cond::Eq)));
            }
            end.push(self.a.cbz_fwd(false, false, T0));
        }
        self.a.add_imm(true, X16, X16, CRT_UNROLL);
        if self.crt_t1 {
            self.a.add_imm(false, T2, T2, CRT_UNROLL);
            self.crt_bound(T2, slow);
        }
        let p = self.a.pos();
        self.a.b(p, lp);
        if !found.is_empty() {
            let mut to_ret = Vec::new();
            for (k, f) in found {
                let here = self.a.pos();
                self.a.fix_bcond(f, here);
                self.a.add_imm(true, X16, X16, k);
                to_ret.push(self.a.bcond_fwd(Cond::Al));
            }
            let here = self.a.pos();
            for t in to_ret {
                self.a.fix_bcond(t, here);
            }
            self.a.mov(false, gp(0), X16);
            self.native_return_imm(0);
        }
        // the end (strchr: not found -> NULL; strrchr: the last match or NULL)
        let here = self.a.pos();
        for e in end {
            self.a.fix_bcond(e, here);
        }
        self.a.mov(false, gp(0), AD);
        self.native_return_imm(0);
    }

    /// strcpy / strcat (`cat`) as the CRTs do them: the destination's end (strcat), then a
    /// forward byte copy, each byte loaded before it is stored and the copy ending with the
    /// terminator it stored (overlapping buffers behave as there: `strcpy(d, d + 1)` shifts
    /// the string down, Wine's msvcrt:string string.c:810). With a T1, a destination end or a
    /// source beyond `CRT_INLINE_MAX` bytes (scanned first, reads only) takes it.
    fn crt_strcpy(&mut self, cat: bool, slow: &mut Vec<usize>) {
        // AD = where the copy goes
        self.a.ldur(4, X16, RSP_, 4);
        if cat {
            self.crt_scan(X16, slow);
            self.a.add(true, AD, X16, T2);
        } else {
            self.a.mov(true, AD, X16);
        }
        // the source's length (T2), then a forward copy of it and the terminator, each byte
        // loaded before it is stored. A source behind the destination (d < s) is only
        // overwritten where it was already read, so the terminator stays where the scan
        // found it; d > s overlapping is undefined (the CRT runs off the end, this stops).
        self.a.ldur(4, X17, RSP_, 8);
        self.crt_scan(X17, slow);
        self.a.add_imm(false, T1, T2, 1);
        self.a.movz(false, T2, 0, 0);
        let cp = self.a.pos();
        self.a.ldr_reg(1, T0, X17, T2, false);
        self.a.str_reg(1, T0, AD, T2, false);
        self.a.add_imm(false, T2, T2, 1);
        self.a.cmp(false, T2, T1);
        let from = self.a.pos();
        self.a.bcond(Cond::Lo, from, cp);
        self.a.mov(false, gp(0), X16);
        self.native_return_imm(0);
    }

    /// T2 = the length of the string at `p` (8 bytes per round, each byte read only after
    /// the previous one was not the terminator); with a T1, the slow path once it reaches
    /// [`CRT_INLINE_MAX`]. Uses T0 and T1.
    fn crt_scan(&mut self, p: R, slow: &mut Vec<usize>) {
        self.a.movz(false, T2, 0, 0);
        let lp = self.a.pos();
        self.a.add(true, T1, p, T2);
        let mut hit = Vec::new();
        for k in 0..CRT_UNROLL {
            self.a.ldr_uoff(1, T0, T1, k);
            hit.push((k, self.a.cbz_fwd(false, false, T0)));
        }
        self.a.add_imm(false, T2, T2, CRT_UNROLL);
        self.crt_bound(T2, slow);
        let p = self.a.pos();
        self.a.b(p, lp);
        let mut out = Vec::new();
        for (k, h) in hit {
            let here = self.a.pos();
            self.a.fix_bcond(h, here);
            if k > 0 {
                self.a.add_imm(false, T2, T2, k);
            }
            out.push(self.a.bcond_fwd(Cond::Al));
        }
        let here = self.a.pos();
        for o in out {
            self.a.fix_bcond(o, here);
        }
    }

    /// Leave for the bound export's T1 once counter `r` reaches [`CRT_INLINE_MAX`] (reads only
    /// so far); without a T1 the inline loop goes on (it beats the emulated x86 body at every
    /// length).
    fn crt_bound(&mut self, r: R, slow: &mut Vec<usize>) {
        if self.crt_t1 {
            self.a.cmp_imm(false, r, CRT_INLINE_MAX);
            slow.push(self.a.bcond_fwd(Cond::Hs));
        }
    }

    /// X16 = this thread's native-heap fast block (host), or the slow path (none yet). The
    /// inline heap paths follow nheap::model exactly (the reference for their reads, checks
    /// and writes; anything it rejects takes T1), on whichever way of the thread's cache
    /// serves the heap.
    fn heap_fast_block(&mut self, h: &super::native::HeapT0, slow: &mut Vec<usize>) {
        if h.hfb_off.is_multiple_of(8) && h.hfb_off < 32768 {
            self.a.ldr_uoff(8, X16, ST, h.hfb_off);
        } else {
            self.a.mov_imm(true, X17, h.hfb_off as u64);
            self.a.ldr_reg(8, X16, ST, X17, false);
        }
        slow.push(self.a.cbz_fwd(true, false, X16));
    }

    /// X16 = the way (from way 0 at X16) whose word at `field` equals W `v`, else the slow
    /// path.
    fn heap_find_way(
        &mut self,
        h: &super::native::HeapT0,
        field: u32,
        v: R,
        slow: &mut Vec<usize>,
    ) {
        let mut found = Vec::new();
        for k in 0..h.ways {
            if k > 0 {
                self.a.add_imm(true, X16, X16, h.way_size);
            }
            self.a.ldr_uoff(4, X17, X16, field);
            self.a.cmp(false, v, X17);
            if k + 1 < h.ways {
                found.push(self.a.bcond_fwd(Cond::Eq));
            } else {
                slow.push(self.a.bcond_fwd(Cond::Ne));
            }
        }
        let here = self.a.pos();
        for f in found {
            self.a.fix_bcond(f, here);
        }
    }

    /// The way at X16 is of its heap's current generation (`HeapT0::gens`: the heap's
    /// generation word against the way's `+12`), else the slow path: the way belongs to a
    /// destroyed heap, whose blocks must not serve the handle's next heap (nheap's ways are
    /// owner-only; the owner drops a stale way in T1). Uses X17 and `t`.
    fn heap_gen_ok(&mut self, h: &super::native::HeapT0, t: R, slow: &mut Vec<usize>) {
        if h.gens == 0 {
            return;
        }
        self.jit.heap_slots();
        self.a.ldr_uoff(4, X17, X16, 4);
        self.a.mov_imm(true, t, h.gen_stride as u64);
        self.a.mul(true, X17, X17, t);
        // heap 0's generation word: process-wide, from the data area (gen_stride and whether
        // the check exists at all are part of `tc::heap_layout`)
        self.host_addr(t, super::HostSlot::HeapGens);
        self.a.add(true, X17, X17, t);
        // a plain load, no acquire: the way is this thread's own (owner-only) and the
        // generation only guards against a destroyed heap; a stale read that still sees the
        // old generation is the store-buffering case nheap's deferred reclamation covers (a
        // T1 entry's count + full fence against the destroy's bump + fence: the span stays
        // the dead heap's until this thread passes a quiescent point, or GRACE), so ordering
        // here buys nothing and LDAR would cost every inline heap call
        self.a.ldr_uoff(4, X17, X17, 0);
        self.a.ldr_uoff(4, t, X16, 12);
        self.a.cmp(false, X17, t);
        slow.push(self.a.bcond_fwd(Cond::Ne));
    }

    /// The slot check of a native block `q` (W) of class `c` (X4) whose span-map entry is
    /// in AD: nheap's `slot_ok` (the run start from the entry's piece, the offset's division
    /// by the block size through the class's reciprocal). Uses x19..x22.
    fn heap_slot_ok(&mut self, _h: &super::native::HeapT0, q: R, slow: &mut Vec<usize>) {
        const X19: R = 19;
        const X20: R = 20;
        const X21: R = 21;
        const X22: R = 22;
        // run = (q & ~0xffff) - piece * 0x10000; off = q - (run + 8)
        let ok = self.a.and_imm(false, X19, q, 0xffff_0000);
        debug_assert!(ok);
        self.a.ubfx(false, X20, AD, 0, 8);
        self.a.lsl_imm(false, X20, X20, 16);
        self.a.sub(false, X19, X19, X20);
        self.a.sub(false, X19, q, X19);
        self.a.sub_imm(false, X19, X19, 8);
        // the class's (recip, block, run_bytes)
        self.jit.heap_slots();
        self.host_addr(X20, super::HostSlot::HeapClasses);
        self.a.add_lsl(true, X20, X20, 4, 4);
        self.a.ldr_uoff(4, X22, X20, 12);
        self.a.cmp(false, X19, X22);
        slow.push(self.a.bcond_fwd(Cond::Hs));
        self.a.ldr_uoff(8, X21, X20, 0);
        self.a.ldr_uoff(4, X22, X20, 8);
        self.a.mul(true, X21, X19, X21);
        self.a.lsr_imm(true, X21, X21, 40);
        self.a.mul(false, X21, X21, X22);
        self.a.cmp(false, X21, X19);
        slow.push(self.a.bcond_fwd(Cond::Ne));
    }

    /// AD = the span-map entry of guest address `q` (W).
    fn heap_span(&mut self, _h: &super::native::HeapT0, q: R) {
        self.jit.heap_slots();
        self.host_addr(X17, super::HostSlot::HeapSpanmap);
        self.a.lsr_imm(false, AD, q, 16);
        self.a.ldr_reg(4, AD, X17, AD, true);
    }

    /// `RtlAllocateHeap(h, flags, size)` (`crt`: None) or a CRT `malloc(size)` on the heap
    /// whose handle is in the variable named by `*crt` (nheap::model::alloc): a block of up to
    /// 128 bytes from the fast block's bin of its class.
    fn heap_alloc(&mut self, crt: Option<(u64, u64)>, slow: &mut Vec<usize>) {
        const X2: R = 2;
        const X3: R = 3;
        const X4: R = 4;
        const X5: R = 5;
        let Some(h) = super::native::HEAP_T0.get().copied() else {
            return;
        };
        if crt.is_some_and(|(v, _)| v == 0) {
            slow.push(self.a.bcond_fwd(Cond::Al));
            return;
        }
        // the size first: a size above the T0 classes leaves after one load and one compare,
        // before the other arguments, the heap handle or the cache are read
        self.a.ldur(4, X3, RSP_, if crt.is_some() { 4 } else { 12 });
        self.a.cmp_imm(false, X3, 128);
        slow.push(self.a.bcond_fwd(Cond::Hi));
        if let Some((var, entry)) = crt {
            // the CRT's heap-handle variable (its guest address, once T1 found it)
            self.host_imm(X17, HostRel::NativeAux(entry), var);
            self.a.ldr_uoff(4, X17, X17, 0);
            slow.push(self.a.cbz_fwd(false, false, X17));
            self.a.adds_imm(false, ZR, X17, 1);
            slow.push(self.a.bcond_fwd(Cond::Eq));
            self.a.ldr_uoff(4, X2, X17, 0);
        } else {
            self.a.ldur(4, X4, RSP_, 8);
            // flags other than HEAP_NO_SERIALIZE
            let ok = self.a.tst_imm(false, X4, 0xffff_fffe);
            debug_assert!(ok);
            slow.push(self.a.bcond_fwd(Cond::Ne));
            self.a.ldur(4, X2, RSP_, 4);
        }
        slow.push(self.a.cbz_fwd(false, false, X2));
        // the way serving this heap
        self.heap_fast_block(&h, slow);
        self.heap_find_way(&h, 0, X2, slow);
        self.heap_gen_ok(&h, X4, slow);
        // c = (max(size, 1) - 1) >> 3
        self.a.movz(false, X4, 1, 0);
        self.a.cmp_imm(false, X3, 0);
        self.a.csel(false, X4, X3, X4, Cond::Ne);
        self.a.sub_imm(false, X4, X4, 1);
        self.a.lsr_imm(false, X4, X4, 3);
        // the bin: X5 + 16 = { head, n }
        self.a.add_lsl(true, X5, X16, X4, 3);
        self.a.ldr_uoff(4, T0, X5, 16);
        self.a.ldr_uoff(4, T1, X5, 20);
        slow.push(self.a.cbz_fwd(false, false, T1));
        slow.push(self.a.cbz_fwd(false, false, T0));
        self.a.movz(false, T2, 0, 0);
        self.a.cmp_imm(false, T1, 1);
        let single = self.a.bcond_fwd(Cond::Eq);
        // the next block: nonzero, a slot of class c of this heap, with a free header
        self.a.ldr_uoff(4, T2, T0, 0);
        slow.push(self.a.cbz_fwd(false, false, T2));
        self.heap_span(&h, T2);
        self.a.ldr_uoff(4, X2, X16, 8);
        self.a.orr_lsl(false, X2, X2, X4, 8);
        let ok = self.a.and_imm(false, X17, AD, 0xffff_ff00);
        debug_assert!(ok);
        self.a.cmp(false, X17, X2);
        slow.push(self.a.bcond_fwd(Cond::Ne));
        self.heap_slot_ok(&h, T2, slow);
        self.a.ldur(4, X17, T2, -8);
        self.a.adds_imm(false, ZR, X17, 1);
        slow.push(self.a.bcond_fwd(Cond::Ne));
        let here = self.a.pos();
        self.a.fix_bcond(single, here);
        // take it: bin = { next, n - 1 }; header = { size, 0 }
        self.a.str_uoff(4, T2, X5, 16);
        self.a.sub_imm(false, T1, T1, 1);
        self.a.str_uoff(4, T1, X5, 20);
        self.a.stur(4, X3, T0, -8);
        self.a.stur(4, ZR, T0, -4);
        self.a.mov(false, gp(0), T0);
        self.native_return_imm(if crt.is_some() { 0 } else { 12 });
    }

    /// `RtlFreeHeap(h, flags, p)` (`crt`: false) or a CRT `free(p)` (nheap::model::free): a
    /// native block of a T0 class of the fast block's heap, allocated, onto its bin.
    fn heap_free(&mut self, crt: bool, slow: &mut Vec<usize>) {
        const X3: R = 3;
        const X4: R = 4;
        const X5: R = 5;
        const X19: R = 19;
        const X20: R = 20;
        let Some(h) = super::native::HEAP_T0.get().copied() else {
            return;
        };
        if crt {
            self.a.ldur(4, X3, RSP_, 4);
        } else {
            self.a.ldur(4, X4, RSP_, 8);
            let ok = self.a.tst_imm(false, X4, 0xffff_fffe);
            debug_assert!(ok);
            slow.push(self.a.bcond_fwd(Cond::Ne));
            self.a.ldur(4, X3, RSP_, 12);
        }
        // NULL: `RtlFreeHeap(heap, flags, NULL)` is TRUE whatever the heap (observed with
        // bindings off: BOOLEAN 1, the last error untouched), `free(NULL)` does nothing. Apps
        // free NULL often (one program's start: 3.8 M of its 3.9 M RtlFreeHeap calls), and the
        // T1 call plus the x86 body cost more than no binding
        let nonnull = self.a.cbz_fwd(false, true, X3);
        self.a.movz(false, gp(0), if crt { 0 } else { 1 }, 0);
        self.native_return_imm(if crt { 0 } else { 12 });
        let here = self.a.pos();
        self.a.fix_bcond(nonnull, here);
        self.a.tst_imm(false, X3, 7);
        slow.push(self.a.bcond_fwd(Cond::Ne));
        self.heap_span(&h, X3);
        // a small block of the heap of one of the ways (a way with no heap has tag 0, never
        // a small block's), a T0 class
        // (kind and class first: a large or Wine block leaves before the way search)
        self.a.lsr_imm(false, X19, AD, 30);
        self.a.cmp_imm(false, X19, 1);
        slow.push(self.a.bcond_fwd(Cond::Ne));
        self.a.ubfx(false, X4, AD, 8, 8);
        self.a.cmp_imm(false, X4, 16);
        slow.push(self.a.bcond_fwd(Cond::Hs));
        let ok = self.a.and_imm(false, X19, AD, 0xffff_0000);
        debug_assert!(ok);
        self.heap_fast_block(&h, slow);
        self.heap_find_way(&h, 8, X19, slow);
        const X20_: R = 20;
        self.heap_gen_ok(&h, X20_, slow);
        self.a.ldr_uoff(4, X17, X16, 4);
        slow.push(self.a.cbz_fwd(false, false, X17));
        self.heap_slot_ok(&h, X3, slow);
        // allocated (header bit 31 clear) and room in the bin
        self.a.ldur(4, X19, X3, -8);
        self.a.tst_imm(false, X19, 0x8000_0000);
        slow.push(self.a.bcond_fwd(Cond::Ne));
        self.a.add_lsl(true, X5, X16, X4, 3);
        self.a.ldr_uoff(4, X19, X5, 20);
        self.a.cmp_imm(false, X19, 64);
        slow.push(self.a.bcond_fwd(Cond::Hs));
        // push: p->next = head; header = FREE; bin = { p, n + 1 }
        self.a.ldr_uoff(4, X20, X5, 16);
        self.a.str_uoff(4, X20, X3, 0);
        self.a.movn(false, X20, 0, 0);
        self.a.stur(4, X20, X3, -8);
        self.a.str_uoff(4, X3, X5, 16);
        self.a.add_imm(false, X19, X19, 1);
        self.a.str_uoff(4, X19, X5, 20);
        if !crt {
            self.a.movz(false, gp(0), 1, 0);
        }
        self.native_return_imm(if crt { 0 } else { 12 });
    }

    fn crt_strlen(&mut self) {
        self.a.ldur(4, X16, RSP_, 4);
        self.a.mov(true, AD, X16);
        // unaligned head
        let head = self.a.pos();
        self.a.tst_imm(true, AD, 7);
        let words = self.a.bcond_fwd(Cond::Eq);
        self.a.ldr_uoff(1, T1, AD, 0);
        let found_b = self.a.cbz_fwd(false, false, T1);
        self.a.add_imm(true, AD, AD, 1);
        let p = self.a.pos();
        self.a.b(p, head);
        let here = self.a.pos();
        self.a.fix_bcond(words, here);
        self.a.mov_imm(true, X17, 0x0101_0101_0101_0101);
        let lp = self.a.pos();
        self.a.ldr_uoff(8, T1, AD, 0);
        self.a.sub(true, T2, T1, X17);
        self.a.bic(true, T2, T2, T1);
        self.a.and_imm(true, T2, T2, 0x8080_8080_8080_8080);
        let hit = self.a.cbz_fwd(true, true, T2);
        self.a.add_imm(true, AD, AD, 8);
        let p = self.a.pos();
        self.a.b(p, lp);
        let here = self.a.pos();
        self.a.fix_bcond(hit, here);
        self.a.rbit(true, T2, T2);
        self.a.clz(true, T2, T2);
        self.a.lsr_imm(true, T2, T2, 3);
        self.a.add(true, AD, AD, T2);
        let here = self.a.pos();
        self.a.fix_bcond(found_b, here);
        self.a.sub(false, gp(0), AD, X16);
        self.native_return_imm(0);
    }

    /// X-reg `r` = the current thread's id (TEB32 ClientId.UniqueThread, TEB + 0x24).
    fn thread_id(&mut self, r: R) {
        self.a.ldr_uoff(8, r, ST, off::FS_BASE);
        self.a.ldr_uoff(4, r, r, 0x24);
    }

    /// `RtlEnterCriticalSection(cs)` fast path, X16 = cs (aligned). Written from the public
    /// `RTL_CRITICAL_SECTION` layout (Microsoft's winnt.h: DebugInfo +0, LockCount +4,
    /// RecursionCount +8, OwningThread +12, LockSemaphore +16, SpinCount +20 on 32-bit) and
    /// the classic NT semantics documented in the published internals literature (Pietrek and
    /// Oney, "Break Free of Code Deadlocks in Critical Sections Under Windows", MSDN Magazine
    /// 2003; Russinovich and Solomon, Windows Internals: LockCount -1 = free, incremented by
    /// every acquirer and waiter; OwningThread = the owner's thread id; RecursionCount = the
    /// owner's nesting). Only the free lock and the owner's own recursion are taken here;
    /// everything else (contention, waiting) is the slow path (native-dlls.md §7,
    /// decision 2026-10-16).
    fn cs_enter(&mut self, slow: &mut Vec<usize>, try_only: bool) {
        self.a.add_imm(true, X17, X16, 4);
        // our own thread id in OwningThread means we hold it (only the owner stores its id,
        // and clears it before releasing): recursion, one atomic increment
        self.thread_id(T2);
        self.a.ldr_uoff(4, T1, X16, 12);
        self.a.cmp(false, T1, T2);
        let mine = self.a.bcond_fwd(Cond::Eq);
        // free (-1) -> held (0), else the slow path (contention, waiting); TryEnter answers
        // FALSE without waiting. A plain load first: a held lock goes to the slow path without
        // the CAS, which would take the contended line exclusively (test and test-and-set;
        // contended pairs ran 30 ns slower than Wine's x86 code with the CAS alone)
        self.a.movn(false, T1, 0, 0);
        self.a.ldr_uoff(4, T0, X17, 0);
        self.a.cmp(false, T0, T1);
        let held = self.a.bcond_fwd(Cond::Ne);
        self.a.movn(false, T0, 0, 0);
        self.a.movz(false, T1, 0, 0);
        self.a.casal(4, T0, T1, X17);
        self.a.movn(false, T1, 0, 0);
        self.a.cmp(false, T0, T1);
        let here = self.a.pos();
        self.a.fix_bcond(held, here);
        if try_only {
            let got = self.a.bcond_fwd(Cond::Eq);
            self.a.movz(false, gp(0), 0, 0);
            self.native_return_imm(4);
            let here = self.a.pos();
            self.a.fix_bcond(got, here);
        } else {
            slow.push(self.a.bcond_fwd(Cond::Ne));
        }
        self.a.str_uoff(4, T2, X16, 12);
        self.a.movz(false, T1, 1, 0);
        self.a.str_uoff(4, T1, X16, 8);
        self.a.movz(false, gp(0), try_only as u32, 0);
        self.native_return_imm(4);
        let here = self.a.pos();
        self.a.fix_bcond(mine, here);
        self.a.movz(false, T0, 1, 0);
        self.a.ldopal(4, 0, T0, ZR, X17);
        self.a.ldr_uoff(4, T0, X16, 8);
        self.a.add_imm(false, T0, T0, 1);
        self.a.str_uoff(4, T0, X16, 8);
        self.a.movz(false, gp(0), try_only as u32, 0);
        self.native_return_imm(4);
    }

    /// `RtlLeaveCriticalSection(cs)` fast path, X16 = cs (aligned); sources as [`Tr::cs_enter`].
    /// A nested leave decrements both counts; the last leave with no other acquirer or waiter
    /// counted in LockCount clears the owner and frees the lock with a CAS 0 -> -1. If an
    /// acquirer arrived meanwhile the CAS fails: owner and nesting are put back and the slow
    /// path (which wakes waiters) does the leave.
    fn cs_leave(&mut self, slow: &mut Vec<usize>) {
        self.a.ldr_uoff(4, T0, X16, 8);
        self.a.cmp_imm(false, T0, 1);
        let last = self.a.bcond_fwd(Cond::Eq);
        slow.push(self.a.bcond_fwd(Cond::Lt));
        // nested
        self.a.sub_imm(false, T0, T0, 1);
        self.a.str_uoff(4, T0, X16, 8);
        self.a.add_imm(true, X17, X16, 4);
        self.a.movn(false, T1, 0, 0);
        self.a.ldopal(4, 0, T1, ZR, X17);
        self.a.movz(false, gp(0), 0, 0);
        self.native_return_imm(4);
        let here = self.a.pos();
        self.a.fix_bcond(last, here);
        self.a.ldr_uoff(4, T1, X16, 4);
        slow.push(self.a.cbz_fwd(false, true, T1));
        self.a.str_uoff(4, ZR, X16, 12);
        self.a.str_uoff(4, ZR, X16, 8);
        self.a.add_imm(true, X17, X16, 4);
        self.a.movz(false, T0, 0, 0);
        self.a.movn(false, T1, 0, 0);
        self.a.casal(4, T0, T1, X17);
        let raced = self.a.cbz_fwd(false, true, T0);
        self.a.movz(false, gp(0), 0, 0);
        self.native_return_imm(4);
        let here = self.a.pos();
        self.a.fix_bcond(raced, here);
        self.thread_id(T1);
        self.a.str_uoff(4, T1, X16, 12);
        self.a.movz(false, T1, 1, 0);
        self.a.str_uoff(4, T1, X16, 8);
        slow.push(self.a.bcond_fwd(Cond::Al));
    }

    /// Run `i` through the interpreter.
    fn helper_inst_body(&mut self, addr: u64, i: &Inst) {
        self.state_canon();
        let cleared_fop =
            self.flags_dead_in && self.f2.is_none() && self.cform.is_none() && !self.carried;
        if cleared_fop {
            // (dead-in cold helper: clear any torn FOP before interp / FaultExit::Dynamic)
            self.a.movz(true, FOP, MATERIALIZED as u32, 0);
            self.fop_stale = false;
        }
        // (an MMX or flag-transparent x87 instruction writes no flag and the stub reloads the
        // record it spilled, so the record's kind stays known: NZCV-CARRIER's edges after it
        // write the carrier from its kind, not from one known only at run time; unless
        // `cleared_fop` just reset `FOP` to `MATERIALIZED`)
        let kept = if !cleared_fop && (crate::interp::mmx::is_mmx(i) || x87_keeps_known(i)) {
            self.known
        } else {
            None
        };
        let p = if self.cfg.single_step && !self.jit.step_hinst.is_null() {
            // the stepping thread's own one, rewritten by each step (only its scratch block
            // points at it, and that block runs on this thread only)
            // SAFETY: compile_single set it to the thread's slot for this translation.
            let slot = unsafe { &mut *self.jit.step_hinst };
            let h = slot.get_or_insert_with(|| Box::new(HInst { addr, inst: *i }));
            **h = HInst { addr, inst: *i };
            &**h as *const HInst as u64
        } else {
            let h = Box::new(HInst { addr, inst: *i });
            let p = &*h as *const HInst as u64;
            self.jit.harena.push(h);
            p
        };
        let p = self.hv(p);
        // (the instruction's own HInst: a per-block host address, relocated)
        self.host_addr(T0, super::HostSlot::Interp);
        self.host_imm(T1, HostRel::HInst(addr), p);
        // x87 instructions too: the interpreter's x87 code compares and converts doubles on the
        // host (`is_nan` of a signalling NaN raises IOC), and FPSR holds MXCSR's flags while
        // generated code runs; helper_fp keeps them across the call (MXCSR.IE from an x87
        // SNaN, x86-emulator.md 10.28 "Open")
        if crate::interp::touches_mxcsr(i.op) || matches!(i.op, Op::X87(_)) {
            self.bl_to(self.stubs.helper_fp);
        } else {
            self.bl_to(self.stubs.helper);
        }
        let pos = self.a.cbz_fwd(true, true, T0);
        // (INTO's #OF is a trap: its context is past the instruction, as interp::exec leaves it)
        let at = if i.op == Op::Into {
            addr + i.len as u64
        } else {
            addr
        };
        self.faults.push((pos, at, FaultExit::Dynamic));
        self.known = kept;
        self.nzcv_live_from = None;
        self.hi_zero = 0;
        self.yc.forget();
        self.nhelpers += 1;
    }

    /// [`Config::lock_faultsplit`]: the end of a locked operation whose LSE atomic has no
    /// granule test: B.NV over the split-lock helper path, its marker ([`split_marker`]:
    /// `scratch`, dead at the atomic, for the back-patch stub's test; ZR for none), then the
    /// helper, where `fault::try_lock_split` resumes a split operand's alignment fault.
    fn split_tail(&mut self, addr: u64, i: &Inst, scratch: R) {
        let done = self.a.b_nv_fwd();
        self.a.mov(true, scratch, scratch);
        self.helper_inst(addr, i);
        let here = self.a.pos();
        self.a.fix_bcond(done, here);
    }

    /// [`Tr::helper_inst_body`] under cause helper (x86-emulator.md 10.46).
    fn helper_inst(&mut self, addr: u64, i: &Inst) {
        // (AVXQ_DEFER: the helper reads and writes the state's upper halves; Config::mmxwb: and
        // the MMX registers)
        if self.yc.has_dirty() || self.yc.has_mm_dirty() {
            self.yflush();
        }
        let k = self.a.tag(cause::HELPER);
        self.helper_inst_body(addr, i);
        self.a.untag(k);
    }

    fn fixed_fault_body(&mut self, addr: u64, f: Fault) {
        self.guest_imm(X16, addr);
        self.a.mov_imm(true, X17, fault_code(f) << 2 | EXIT_FAULT);
        self.b_to(self.stubs.exit);
    }

    /// [`Tr::fixed_fault_body`] under cause exit (x86-emulator.md 10.46).
    /// The exit stub reads the flags from the lazy record (Config::statemap: a pending or
    /// FLAGS2 record is written first).
    fn fixed_fault(&mut self, addr: u64, f: Fault) {
        self.state_canon();
        let k = self.a.tag(cause::EXIT);
        self.fixed_fault_body(addr, f);
        self.a.untag(k);
    }

    // ---- memory ----

    fn tso_for(&self, m: &Mem) -> Tso {
        let stack = m.index == NO_REG && m.seg == Seg::None && m.base == reg::RSP as u8;
        if (self.cfg.tso_stack_exempt && stack) || self.cfg.tso == Tso::Hardware {
            Tso::None
        } else {
            self.cfg.tso
        }
    }

    /// Address of `m` as (register, simm9 offset).
    fn mem_addr(&mut self, m: &Mem) -> (R, i32) {
        if m.index == NO_REG
            && m.seg == Seg::None
            && !m.addr32
            && m.base != NO_REG
            && (-256..=255).contains(&m.disp)
        {
            return (gp(m.base), m.disp as i32);
        }
        if m.addr32 && m.seg == Seg::None {
            return self.mem_addr32(m);
        }
        let mut r: Option<R> = None;
        if m.base != NO_REG && m.index != NO_REG {
            self.a
                .add_lsl(true, AD, gp(m.base), gp(m.index), m.scale as u32);
            r = Some(AD);
        } else if m.base != NO_REG {
            r = Some(gp(m.base));
        } else if m.index != NO_REG {
            self.a.lsl_imm(true, AD, gp(m.index), m.scale as u32);
            r = Some(AD);
        }
        let mut offv = m.disp;
        let need_fold =
            m.addr32 || m.seg != Seg::None || !(-256..=255).contains(&offv) || r.is_none();
        if need_fold {
            match r {
                None => {
                    if self.riprel {
                        self.guest_imm(AD, offv as u64);
                    } else {
                        self.a.mov_imm(true, AD, offv as u64);
                    }
                }
                Some(b) => {
                    if offv == 0 {
                        if b != AD {
                            self.a.mov(true, AD, b);
                        }
                    } else if (0..4096).contains(&offv) {
                        self.a.add_imm(true, AD, b, offv as u32);
                    } else if (-4095..0).contains(&offv) {
                        self.a.sub_imm(true, AD, b, (-offv) as u32);
                    } else {
                        self.a.mov_imm(true, X17, offv as u64);
                        self.a.add(true, AD, b, X17);
                    }
                }
            }
            offv = 0;
            if m.addr32 {
                self.a.mov(false, AD, AD);
            }
            match m.seg {
                Seg::None => {}
                Seg::Fs | Seg::Gs => {
                    let o = if m.seg == Seg::Fs {
                        off::FS_BASE
                    } else {
                        off::GS_BASE
                    };
                    self.a.ldr_uoff(8, X17, ST, o);
                    self.a.add(true, AD, AD, X17);
                }
            }
            r = Some(AD);
        }
        (r.unwrap_or(AD), offv as i32)
    }

    /// [`Tr::mem_addr`] for 32-bit address arithmetic (i386 guests, 0x67) without a segment:
    /// x86 wraps the sum at 4 GB, so it is computed with W operations (which zero-extend)
    /// instead of 64-bit ones and a UXTW. In i386 guests (only: a 0x67 prefix in 64-bit code
    /// truncates registers whose upper halves may be set, and its faults are not reported
    /// modulo 4 GB) GPRs hold zero-extended values (asserted on entry, `JitThread::run`), so
    /// a lone base register is already the address, and two cases skip the arithmetic
    /// altogether, the displacement going into the access's own offset:
    /// - a displacement in [-256, 0]: only a base below 256 (the null region, never mapped)
    ///   would wrap, to a host address near 2^64 that faults as the guest access would (the
    ///   fault address is reported modulo 4 GB);
    /// - ESP plus up to 255: a stack pointer is never within 255 bytes of 4 GB.
    fn mem_addr32(&mut self, m: &Mem) -> (R, i32) {
        let d = m.disp as i32 as i64;
        let has_b = m.base != NO_REG;
        let has_i = m.index != NO_REG;
        let r = match (has_b, has_i) {
            (true, false) => {
                if self.cfg.bits32
                    && ((-256..=0).contains(&d)
                        || (m.base == reg::RSP as u8 && (0..=255).contains(&d)))
                {
                    return (gp(m.base), d as i32);
                }
                gp(m.base)
            }
            (true, true) => {
                self.a
                    .add_lsl(false, AD, gp(m.base), gp(m.index), m.scale as u32);
                AD
            }
            (false, true) => {
                if !(-4095..4096).contains(&d) && !(self.cfg.bits32 && (-256..=0).contains(&d)) {
                    // [disp32 + index*s]: the constant, then one shifted ADD (W: wraps as x86)
                    self.a.mov_imm(false, X17, d as u32 as u64);
                    self.a.add_lsl(false, AD, X17, gp(m.index), m.scale as u32);
                    return (AD, 0);
                }
                self.a.lsl_imm(false, AD, gp(m.index), m.scale as u32);
                AD
            }
            (false, false) => {
                self.nopic |= self.riprel;
                self.a.mov_imm(true, AD, d as u32 as u64);
                return (AD, 0);
            }
        };
        if self.cfg.bits32 && r == AD && (-256..=0).contains(&d) {
            return (AD, d as i32);
        }
        self.add_w_disp(AD, r, d);
        (AD, 0)
    }

    /// `rd = rn + d` in 32 bits (W operations: the sum wraps at 4 GB): one ADD/SUB for a 12-bit
    /// displacement; below 16 MiB, ADD/SUB #hi, LSL #12 (and #lo) when that is shorter than the
    /// constant; else the constant in X17 and an ADD.
    fn add_w_disp(&mut self, rd: R, rn: R, d: i64) {
        let d = d as i32 as i64;
        let (neg, m) = (d < 0, d.unsigned_abs() as u32);
        if m < 4096 {
            if neg {
                self.a.sub_imm(false, rd, rn, m);
            } else {
                self.a.add_imm(false, rd, rn, m);
            }
            return;
        }
        let v = d as u32;
        let two_words = ![0, 0xffff].contains(&(v & 0xffff))
            && ![0, 0xffff].contains(&(v >> 16))
            && super::a64::logical_imm(v as u64, 32).is_none();
        if m < 1 << 24 && (two_words || m & 0xfff == 0) {
            let (hi, lo) = (m >> 12, m & 0xfff);
            if neg {
                self.a.sub_imm_lsl12(false, rd, rn, hi);
                if lo != 0 {
                    self.a.sub_imm(false, rd, rd, lo);
                }
            } else {
                self.a.add_imm_lsl12(false, rd, rn, hi);
                if lo != 0 {
                    self.a.add_imm(false, rd, rd, lo);
                }
            }
            return;
        }
        self.a.mov_imm(false, X17, v as u64);
        self.a.add(false, rd, rn, X17);
    }

    /// [`Tr::mem_addr`] for an access's own address (loads and stores): with
    /// [`Config::addr32_fold`], an i386 `[base+disp]` or `[base+index*s+disp]` with
    /// 0 < disp <= 255 is the base register (or base + index with W operations: that sum wraps
    /// at 4 GB) and the displacement the access's offset, one word fewer. Past 4 GB the host
    /// address lands in the guard (`addr32_guard`) and faults where the guest's, wrapped below
    /// 256, faults in the null region.
    ///
    /// With [`Config::addr32_carry`], the address the instruction before left in AD
    /// ([`Tr::ad_carry`]: a plain MOV's, of the
    /// same base, index and scale) serves when nothing was emitted since (AD and the registers
    /// are as that access left them: guest registers change only through emitted code, and the
    /// MOV wrote neither) and this one's displacement is within -256..=255 of it: past 4 GB the
    /// guard, as above; a negative one wraps a W address below 256 to near 2^64 (unmapped),
    /// as [`Tr::mem_addr32`]'s. Not where control may also enter ([`Tr::xjoin`]).
    fn access_addr(&mut self, m: &Mem) -> (R, i32) {
        let d = m.disp as i32;
        if let Some((c, d0, pos)) = self.ad_carry.take()
            && self.cfg.addr32_carry
            && pos == self.a.pos()
            && m.addr32
            && m.seg == Seg::None
            && (c.base, c.index, c.scale) == (m.base, m.index, m.scale)
            && (-256..=255).contains(&d.wrapping_sub(d0))
        {
            return (AD, d.wrapping_sub(d0));
        }
        if !(self.cfg.addr32_fold
            && self.cfg.bits32
            && m.addr32
            && m.seg == Seg::None
            && m.base != NO_REG
            && (1..=255).contains(&d))
        {
            return self.mem_addr(m);
        }
        if m.index == NO_REG {
            return (gp(m.base), d);
        }
        self.a
            .add_lsl(false, AD, gp(m.base), gp(m.index), m.scale as u32);
        (AD, d)
    }

    /// `b + off` in a register.
    fn fold(&mut self, b: R, off: i32) -> R {
        match off {
            0 => b,
            o if o > 0 => {
                self.a.add_imm(true, AD, b, o as u32);
                AD
            }
            o => {
                self.a.sub_imm(true, AD, b, (-o) as u32);
                AD
            }
        }
    }

    /// `[base, index{, lsl #log2(size)}]` when `m` fits AArch64's register-offset form.
    fn reg_offset(&self, m: &Mem, size: u8) -> Option<(R, R, bool)> {
        if m.base == NO_REG || m.index == NO_REG || m.disp != 0 || m.seg != Seg::None || m.addr32 {
            return None;
        }
        let lg = size.trailing_zeros() as u8;
        match m.scale {
            0 => Some((gp(m.base), gp(m.index), false)),
            sc if sc == lg => Some((gp(m.base), gp(m.index), true)),
            _ => None,
        }
    }

    /// `[base, #disp]` with AArch64's scaled unsigned offset, for displacements past LDUR's
    /// 9 bits: any base in 64-bit addressing, ESP in i386 guests (a stack pointer is never
    /// within 32 KB of 4 GB; other registers, and ESP under 0x67 in 64-bit code, need the
    /// wrap, [`Tr::mem_addr32`]), and any base under 16 KiB with [`Config::addr32_fold`]
    /// (past 4 GB, the guard; [`Tr::access_addr`]).
    fn uoff(&self, m: &Mem, size: u8) -> Option<(R, u32)> {
        let d = m.disp;
        let ok = m.index == NO_REG
            && m.seg == Seg::None
            && m.base != NO_REG
            && (!m.addr32
                || (self.cfg.bits32
                    && (m.base == reg::RSP as u8 || (self.cfg.addr32_fold && d < 16 << 10))))
            && d > 255
            && d % size as i64 == 0
            && d / (size as i64) < 4096;
        ok.then(|| (gp(m.base), d as u32))
    }

    fn ld(&mut self, size: u8, rt: R, m: &Mem) {
        let t = self.tso_for(m);
        if t == Tso::None
            && let Some((b, ix, sh)) = self.reg_offset(m, size)
        {
            self.a.ldr_reg(size, rt, b, ix, sh);
            return;
        }
        if matches!(t, Tso::None | Tso::Hardware)
            && let Some((b, d)) = self.uoff(m, size)
        {
            self.a.ldr_uoff(size, rt, b, d);
            return;
        }
        let (b, off) = self.access_addr(m);
        match t {
            Tso::None | Tso::Hardware => {
                self.a.ldur(size, rt, b, off);
                if b != rt {
                    self.mem_hint = Some((*m, b, off));
                }
            }
            Tso::Rcpc => self.a.ldapur(size, rt, b, off),
            Tso::AcqRel => {
                let b = self.fold(b, off);
                self.a.ldar(size, rt, b);
            }
            Tso::Fence => {
                self.a.ldur(size, rt, b, off);
                self.a.dmb_ishld();
            }
        }
        self.note_ad(m, b, off, rt, t);
    }

    /// After a plain MOV's access through AD ([`Tr::ad_src`]): AD still holds the address
    /// (minus `off`) for the next instruction ([`Tr::access_addr`]), unless the access folded
    /// the offset into it (AcqRel) or loaded into it.
    fn note_ad(&mut self, m: &Mem, b: R, off: i32, rt: R, t: Tso) {
        if self.ad_src
            && self.cfg.addr32_carry
            && b == AD
            && rt != AD
            && t != Tso::AcqRel
            && m.addr32
            && m.seg == Seg::None
        {
            self.ad_next = Some((*m, (m.disp as i32).wrapping_sub(off), self.a.pos()));
        }
    }

    /// The store of a read-modify-write: through the address its load computed when that is
    /// still at hand (`mem_hint`: the emitters that call this write no register it lives in
    /// between their read and this write), else as [`Tr::write`].
    fn write_rmw(&mut self, o: &Operand, size: u8, src: R) {
        if let Operand::Mem(m) = *o
            && let Some((hm, b, off)) = self.mem_hint.take()
            && hm == m
            && matches!(self.tso_for(&m), Tso::None | Tso::Hardware)
        {
            self.a.stur(size, src, b, off);
            return;
        }
        self.write(o, size, src);
    }

    fn st(&mut self, size: u8, rt: R, m: &Mem) {
        let t = self.tso_for(m);
        if t == Tso::None
            && let Some((b, ix, sh)) = self.reg_offset(m, size)
        {
            self.a.str_reg(size, rt, b, ix, sh);
            return;
        }
        if matches!(t, Tso::None | Tso::Hardware)
            && let Some((b, d)) = self.uoff(m, size)
        {
            self.a.str_uoff(size, rt, b, d);
            return;
        }
        let (b, off) = self.access_addr(m);
        match t {
            Tso::None | Tso::Hardware => self.a.stur(size, rt, b, off),
            Tso::Rcpc => self.a.stlur(size, rt, b, off),
            Tso::AcqRel => {
                let b = self.fold(b, off);
                self.a.stlr(size, rt, b);
            }
            Tso::Fence => {
                self.a.dmb_ish();
                self.a.stur(size, rt, b, off);
            }
        }
        self.note_ad(m, b, off, rt, t);
    }

    /// Vector load of `size` bytes (16 = whole register, 8/4 = zero-extended scalar). Under
    /// RCpc ordering it is one or two LDAPURs through GPRs (no RCpc vector loads before
    /// FEAT_LRCPC3); the other ordered modes use a barrier.
    fn vld(&mut self, size: u8, vt: V, m: &Mem, align: bool, addr: u64) {
        let t = self.tso_for(m);
        if !align
            && t == Tso::None
            && let Some((b, ix, sh)) = self.reg_offset(m, size)
        {
            self.a.vldr_reg(size, vt, b, ix, sh);
            return;
        }
        let (b, off) = self.access_addr(m);
        let (b, off) = if align {
            // (Config::shuf_single: a displacement that is a multiple of 16 leaves the alignment
            // the base's, and stays in the access)
            let (b, off) = if self.cfg.shuf_single && off % 16 == 0 {
                (b, off)
            } else {
                (self.fold(b, off), 0)
            };
            self.align_check(b, addr);
            (b, off)
        } else {
            (b, off)
        };
        match t {
            Tso::None => self.a.vldur(size, vt, b, off),
            Tso::Rcpc if self.cfg.vec_plain => self.a.vldur(size, vt, b, off),
            Tso::Rcpc if self.cfg.vec_fence => {
                self.a.vldur(size, vt, b, off);
                self.a.dmb_ishld();
            }
            Tso::Rcpc => {
                let (b, off) = if off > 255 - 8 {
                    (self.fold(b, off), 0)
                } else {
                    (b, off)
                };
                match size {
                    16 => {
                        self.a.ldapur(8, X16, b, off);
                        self.a.ldapur(8, X17, b, off + 8);
                        self.a.fmov_to_fp(true, vt, X16);
                        self.a.ins_d1_gpr(vt, X17);
                    }
                    8 => {
                        self.a.ldapur(8, X16, b, off);
                        self.a.fmov_to_fp(true, vt, X16);
                    }
                    _ => {
                        self.a.ldapur(4, X16, b, off);
                        self.a.fmov_to_fp(false, vt, X16);
                    }
                }
            }
            _ => {
                self.a.vldur(size, vt, b, off);
                self.a.dmb_ishld();
            }
        }
    }

    fn vst(&mut self, size: u8, vt: V, m: &Mem, align: bool, addr: u64) {
        let t = self.tso_for(m);
        if !align
            && t == Tso::None
            && let Some((b, ix, sh)) = self.reg_offset(m, size)
        {
            self.a.vstr_reg(size, vt, b, ix, sh);
            return;
        }
        let (b, off) = self.access_addr(m);
        let (b, off) = if align {
            // (Config::shuf_single: a displacement that is a multiple of 16 leaves the alignment
            // the base's, and stays in the access)
            let (b, off) = if self.cfg.shuf_single && off % 16 == 0 {
                (b, off)
            } else {
                (self.fold(b, off), 0)
            };
            self.align_check(b, addr);
            (b, off)
        } else {
            (b, off)
        };
        match t {
            Tso::None => self.a.vstur(size, vt, b, off),
            Tso::Rcpc if self.cfg.vec_plain => self.a.vstur(size, vt, b, off),
            Tso::Rcpc if self.cfg.vec_fence => {
                self.a.dmb_ishst();
                self.a.vstur(size, vt, b, off);
            }
            Tso::Rcpc => {
                let (b, off) = if off > 255 - 8 {
                    (self.fold(b, off), 0)
                } else {
                    (b, off)
                };
                match size {
                    16 => {
                        self.a.fmov_from_fp(true, X16, vt);
                        self.a.umov_d1(X17, vt);
                        self.a.stlur(8, X16, b, off);
                        self.a.stlur(8, X17, b, off + 8);
                    }
                    8 => {
                        self.a.fmov_from_fp(true, X16, vt);
                        self.a.stlur(8, X16, b, off);
                    }
                    _ => {
                        self.a.fmov_from_fp(false, X16, vt);
                        self.a.stlur(4, X16, b, off);
                    }
                }
            }
            _ => {
                self.a.dmb_ish();
                self.a.vstur(size, vt, b, off);
            }
        }
    }

    fn align_check(&mut self, b: R, addr: u64) {
        self.a.tst_imm(true, b, 15);
        let p = self.a.bcond_fwd(Cond::Ne);
        self.faults.push((
            p,
            addr,
            FaultExit::Fixed(fault_code(Fault::GeneralProtection)),
        ));
    }

    // ---- operands ----

    /// Value of `o` (zero-extended to `size`) in a register; may return a guest register.
    fn read(&mut self, o: &Operand, size: u8, tmp: R) -> R {
        match *o {
            // 32-bit operands are consumed by W-register ops (which ignore the upper half), so
            // the guest register serves as is; set_flags zero-extends what it records.
            Operand::Gpr { num, size: 8 | 4 } => gp(num),
            Operand::Gpr { num, size: s } => {
                self.a.uxt(tmp, gp(num), s);
                tmp
            }
            Operand::High8(n) => {
                self.a.ubfx(true, tmp, gp(n), 8, 8);
                tmp
            }
            Operand::Mem(m) => {
                self.ld(size, tmp, &m);
                tmp
            }
            Operand::Imm(v) => {
                self.a.mov_imm(true, tmp, v as u64 & mask(size));
                tmp
            }
            _ => {
                self.a.movz(true, tmp, 0, 0);
                tmp
            }
        }
    }

    /// Like [`Tr::read`] but always into `tmp`.
    fn read_copy(&mut self, o: &Operand, size: u8, tmp: R) -> R {
        let r = self.read(o, size, tmp);
        if r != tmp {
            self.a.mov(size == 8, tmp, r);
        }
        tmp
    }

    fn write(&mut self, o: &Operand, size: u8, src: R) {
        match *o {
            Operand::Gpr { num, size: 8 } => {
                if gp(num) != src {
                    self.a.mov(true, gp(num), src);
                }
            }
            Operand::Gpr { num, size: 4 } => self.a.mov(false, gp(num), src),
            Operand::Gpr { num, size: 2 } => self.a.bfi(true, gp(num), src, 0, 16),
            Operand::Gpr { num, .. } => self.a.bfi(true, gp(num), src, 0, 8),
            Operand::High8(n) => self.a.bfi(true, gp(n), src, 8, 8),
            Operand::Mem(m) => self.st(size, src, &m),
            _ => {}
        }
    }

    // ---- flags ----

    fn set_flags_body(&mut self, live: u64, kind: u64, size: u8, res: R, a: R, b: Src) {
        debug_assert!(self.f2.is_none(), "a producer after a pending flag record");
        if live == 0 || self.elide {
            self.known = None;
            self.nzcv_live_from = None;
            return;
        }
        self.a.movz(true, FOP, flag_op(kind, size) as u32, 0);
        self.fop_stale = false;
        match size {
            8 => self.a.mov(true, FRES, res),
            s => self.a.uxt(FRES, res, s),
        }
        // LOGIC's flags come from the result alone (crate::flags: CF/OF/AF clear), and no
        // evaluator reads its operands: `cond`, `cf_value`/`cf_dynamic` and the dynamic
        // dispatches take the result or a constant for LOGIC, `af_dynamic` masks a ^ b ^ r
        // by the kind, and the interpreter and the fault path's lazy flags ignore src1/src2
        // for it. The operand moves were dead (x86-emulator.md 10.37).
        if kind != LOGIC {
            self.a.mov(size == 8, FS1, a);
            match b {
                Src::R(r) => self.a.mov(size == 8, FS2, r),
                Src::I(v) => self.a.mov_imm(true, FS2, v),
            }
        }
        self.known = Some((kind, size));
        self.nzcv_live_from = None;
    }

    /// [`Tr::set_flags_body`] under cause flags (x86-emulator.md 10.46).
    fn set_flags(&mut self, live: u64, kind: u64, size: u8, res: R, a: R, b: Src) {
        let k = self.a.tag(cause::FLAGS);
        self.set_flags_body(live, kind, size, res, a, b);
        self.a.untag(k);
    }

    /// The guest register a 32/64-bit GPR destination lives in.
    fn dst_reg(d: &Operand) -> Option<R> {
        match *d {
            Operand::Gpr { num, size: 4 | 8 } => Some(gp(num)),
            _ => None,
        }
    }

    fn cmp_sized(&mut self, a: R, b: R, size: u8, add: bool) {
        match size {
            8 | 4 => {
                if add {
                    self.a.cmn(size == 8, a, b)
                } else {
                    self.a.cmp(size == 8, a, b)
                }
            }
            s => {
                let sh = 64 - 8 * s as u32;
                self.a.lsl_imm(true, X16, a, sh);
                self.a.lsl_imm(true, X17, b, sh);
                if add {
                    self.a.cmn(true, X16, X17)
                } else {
                    self.a.cmp(true, X16, X17)
                }
            }
        }
    }

    fn cmp_res0(&mut self, size: u8) {
        match size {
            8 | 4 => self.a.cmp_imm(size == 8, FRES, 0),
            s => {
                self.a.lsl_imm(true, X16, FRES, 64 - 8 * s as u32);
                self.a.cmp_imm(true, X16, 0);
            }
        }
    }

    /// LEA straight into a guest register (`sf` false: 32-bit result, zero-extended).
    fn lea_into(&mut self, rd: R, sf: bool, m: &Mem) {
        let disp = m.disp;
        let has_b = m.base != NO_REG;
        let has_i = m.index != NO_REG;
        match (has_b, has_i) {
            (true, true) => self
                .a
                .add_lsl(sf, rd, gp(m.base), gp(m.index), m.scale as u32),
            (false, true) => self.a.lsl_imm(sf, rd, gp(m.index), m.scale as u32),
            (true, false) => {
                if disp == 0 {
                    self.a.mov(sf, rd, gp(m.base));
                } else if (0..4096).contains(&disp) {
                    self.a.add_imm(sf, rd, gp(m.base), disp as u32);
                    return;
                } else if (-4095..0).contains(&disp) {
                    self.a.sub_imm(sf, rd, gp(m.base), (-disp) as u32);
                    return;
                } else {
                    self.a.mov_imm(sf, X17, disp as u64);
                    self.a.add(sf, rd, gp(m.base), X17);
                    return;
                }
            }
            (false, false) => {
                if self.riprel && sf {
                    self.guest_imm(rd, disp as u64);
                } else {
                    self.nopic |= self.riprel;
                    self.a.mov_imm(sf, rd, disp as u64);
                }
                return;
            }
        }
        if disp == 0 {
            if !sf {
                // already a 32-bit op
            }
        } else if (0..4096).contains(&disp) {
            self.a.add_imm(sf, rd, rd, disp as u32);
        } else if (-4095..0).contains(&disp) {
            self.a.sub_imm(sf, rd, rd, (-disp) as u32);
        } else {
            self.a.mov_imm(sf, X17, disp as u64);
            self.a.add(sf, rd, rd, X17);
        }
    }

    /// Set NZCV so that the returned AArch64 condition holds iff x86 condition `cc` does.
    /// May call a helper (clobbers x19/x20 and x16/x17).
    fn cond_body(&mut self, cc: u8) -> Cond {
        let neg = cc & 1 != 0;
        let b = cc >> 1;
        if let Some(kind) = self.nz_cur.take()
            && let Some(c) = nz_map(kind, b)
        {
            return if neg { c.invert() } else { c };
        }
        // (Config::flags2: from the pending producer's registers, else its record written now)
        if self.f2.is_some() {
            if let Some(c) = self.f2_cond(b) {
                return if neg { c.invert() } else { c };
            }
            self.f2_canon();
        }
        let uses_cf = matches!(b, 1 | 3);
        if let Some((kind, size)) = self.known {
            let c = match kind {
                SUB | DEC if b != 5 && !(kind == DEC && uses_cf) => {
                    self.cmp_sized(FS1, FS2, size, false);
                    sub_map(b)
                }
                ADD | INC if b != 5 && !uses_cf => {
                    self.cmp_sized(FS1, FS2, size, true);
                    sub_map(b)
                }
                ADD if b == 1 => {
                    self.cmp_sized(FS1, FS2, size, true);
                    Some(Cond::Hs)
                }
                LOGIC if b != 5 => {
                    self.cmp_res0(size);
                    sub_map(b)
                }
                SHL | SHR | SAR if b == 2 || b == 4 => {
                    self.cmp_res0(size);
                    sub_map(b)
                }
                // ZF / SF of ADC / SBB from the result (Octane's `cond cc=5 kind=10 size=1`,
                // 3.5 M helper calls in 25 s: XPERF-DISPATCH, docs/designs/x86-dispatch2.md)
                ADC | SBB if self.cfg.dispatch2 && (b == 2 || b == 4) => {
                    self.cmp_res0(size);
                    sub_map(b)
                }
                // CF of a right shift (and of BT, recorded as SHR by bit+1): the last bit out
                SHR if b == 1 && size >= 4 => {
                    self.a.sub_imm(true, X17, FS2, 1);
                    self.a.lsrv(true, X17, FS1, X17);
                    self.a.tst_imm(true, X17, 1);
                    Some(Cond::Ne)
                }
                MATERIALIZED => return self.cond_from_rflags(cc),
                // NZCV-CARRIER: the record form of the carrier (C = NOT CF, a SUB's polarity)
                NZCV if b != 5 => {
                    self.a.msr_nzcv(FS2);
                    sub_map(b)
                }
                _ => None,
            };
            if let Some(c) = c {
                return if neg { c.invert() } else { c };
            }
        }
        // CF (B/AE, ADC/SBB's carry-in) computed inline for the producers the paths above do
        // not cover: ADC/SBB chains, shifts, INC/DEC and unknown producers (one game's
        // i386 code evaluated 2 M CF conditions per second in the helper)
        if b == 1 && self.cf_value() {
            self.a.cmp_imm(false, X17, 0);
            return if neg { Cond::Eq } else { Cond::Ne };
        }
        // PF (P/NP): every lazy kind takes it from the result's low byte, a materialized state
        // from RFLAGS (one game's i386 code evaluated 0.4 M parity conditions per second
        // in the helper, mostly after TEST of an x87 status word)
        if b == 5 {
            self.pf_value();
            self.a.cmp_imm(false, X17, 0);
            return if neg { Cond::Eq } else { Cond::Ne };
        }
        // ZF / SF of an unknown producer: every lazy kind takes them from the result at its
        // size, a materialized state from RFLAGS (after LSE atomics and other
        // run-time-kind producers these went to the helper)
        if self.known.is_none() && (b == 2 || b == 4) {
            self.zs_dynamic(b == 2);
            self.a.cmp_imm(false, X17, 0);
            return if neg { Cond::Eq } else { Cond::Ne };
        }
        if self.known.is_none() && b != 5 {
            return self.cond_dynamic(b, neg);
        }
        self.call_helper(super::HostSlot::Cond, cc as u64);
        self.a.cmp_imm(true, T0, 0);
        Cond::Ne
    }

    /// [`Tr::cond_body`] under cause flags (x86-emulator.md 10.46).
    fn cond(&mut self, cc: u8) -> Cond {
        let k = self.a.tag(cause::FLAGS);
        let r = self.cond_body(cc);
        self.a.untag(k);
        r
    }

    /// ROL / ROR of any size by an immediate or CL, flags live or not (the flag-free immediate
    /// forms have their own paths above). Only CF and OF change, so other live flags are
    /// materialized first; a zero masked count changes nothing. One game's i386 code ran 1 M
    /// byte rotates per second through the helper.
    fn rotate(&mut self, i: &Inst, live: u64) {
        let s = i.size;
        let sf = s == 8;
        let bits = 8 * s as u32;
        let [d, src, _] = i.ops;
        let rol = i.op == Op::Rol;
        let cmask: u32 = if sf { 63 } else { 31 };
        let flags = live & (fl::CF | fl::OF) != 0;
        // (a zero immediate count writes no flag: nothing is materialized, so the record stays
        // the one `known` names; RMWPEND's one-byte CF save after it relies on that, and a
        // materialized RFLAGS there lost PF/AF/ZF/SF at a fault, DOA-FUZZ-GRANULE-40M class C)
        let zero = matches!(src, Operand::Imm(c) if (c as u64 as u32) & cmask == 0);
        if flags && !zero && live & !(fl::CF | fl::OF) != 0 {
            self.materialize_flags(1);
        }
        // the value first: a memory operand's address goes through AD, which then holds CL
        let a = match src {
            Operand::Imm(c) if (c as u64 as u32) & cmask == 0 => {
                // a count of 0 still writes a 32-bit register: its upper half is cleared
                // (`rorl $0,%r8d`, `roll $32,%r12d`; exec_fuzz)
                if let Operand::Gpr { num, size: 4 } = d {
                    self.a.mov(false, gp(num), gp(num));
                }
                return;
            }
            _ => self.read_copy(&d, s, T0),
        };
        // count: an immediate or CL & mask (zero: skip at run time)
        let mut skip = None;
        let imm = match src {
            Operand::Imm(c) => {
                let c = (c as u64 as u32) & cmask;
                if c == 0 {
                    return;
                }
                Some(c % bits)
            }
            _ => {
                self.a.and_imm(false, AD, gp(1), cmask as u64);
                skip = Some(self.a.cbz_fwd(false, false, AD));
                if s < 4 {
                    self.a.and_imm(false, AD, AD, bits as u64 - 1);
                }
                None
            }
        };
        if s >= 4 {
            match imm {
                Some(r) => {
                    let amt = if rol { (bits - r) % bits } else { r };
                    self.a.extr(sf, T2, a, a, amt);
                }
                None => {
                    if rol {
                        self.a.sub(sf, X16, ZR, AD);
                        self.a.rorv(sf, T2, a, X16);
                    } else {
                        self.a.rorv(sf, T2, a, AD);
                    }
                }
            }
        } else {
            // the value twice side by side, then one shift
            self.a.orr_lsl(true, T1, a, a, bits);
            match imm {
                Some(r) => {
                    let sh = if rol { (bits - r) % bits } else { r };
                    if rol && r == 0 {
                        self.a.mov(true, T2, a);
                    } else {
                        self.a.lsr_imm(true, T2, T1, sh);
                    }
                }
                None => {
                    if rol {
                        self.a.movz(false, X16, bits, 0);
                        self.a.sub(true, X16, X16, AD);
                        self.a.lsrv(true, T2, T1, X16);
                    } else {
                        self.a.lsrv(true, T2, T1, AD);
                    }
                }
            }
            self.a
                .and_imm(false, T2, T2, if s == 1 { 0xff } else { 0xffff });
        }
        self.write(&d, s, T2);
        if flags {
            // CF: ROL the low bit of the result, ROR its top bit; OF: the top bit XOR CF (ROL),
            // the two top bits XORed (ROR)
            if rol {
                self.a.and_imm(false, X16, T2, 1);
                self.a.lsr_imm(true, X17, T2, bits - 1);
                self.a.eor(false, X17, X17, X16);
            } else {
                self.a.lsr_imm(true, X16, T2, bits - 1);
                self.a.lsr_imm(true, X17, T2, bits - 2);
                self.a.eor(false, X17, X17, X16);
            }
            self.a.and_imm(false, X17, X17, 1);
            self.a.ldr_uoff(8, T1, ST, off::RFLAGS);
            self.a.mov_imm(true, AD, fl::CF | fl::OF);
            self.a.bic(true, T1, T1, AD);
            self.a.orr(true, T1, T1, X16);
            self.a.orr_lsl(true, T1, T1, X17, 11);
            self.a.str_uoff(8, T1, ST, off::RFLAGS);
            self.a.movz(true, FOP, MATERIALIZED as u32, 0);
        }
        if let Some(p) = skip {
            if s == 4 && matches!(d, Operand::Gpr { .. }) {
                // a zero count still zero-extends a 32-bit register
                let done = self.a.bcond_fwd(Cond::Al);
                let here = self.a.pos();
                self.a.fix_bcond(p, here);
                self.write(&d, 4, a);
                let here = self.a.pos();
                self.a.fix_bcond(done, here);
            } else {
                let here = self.a.pos();
                self.a.fix_bcond(p, here);
            }
            self.known = None;
        } else if flags {
            self.known = Some((MATERIALIZED, 0));
            self.fop_stale = false;
        }
        self.nzcv = None;
    }

    /// SHL / SHR / SAR by CL with live flags (crate::interp's semantics: a zero count leaves
    /// the flags alone but still zero-extends a 32-bit register; otherwise the lazy flags of
    /// the masked count). One game's i386 code ran 1.1 M per second through the helper.
    fn shift_cl(&mut self, i: &Inst, live: u64) {
        let s = i.size;
        let sf = s == 8;
        let d = i.ops[0];
        // Defensive: `live != 0` here so `f2_canon` already cleared `fop_stale`; if it were ever
        // still set, clear before `skip` so both `cl == 0` and `cl != 0` paths leave valid `FOP`.
        self.fop_clear_if_dirty();
        let a = self.read_copy(&d, s, T0);
        // (the count in T1: a memory destination's address may take AD and x17)
        self.a.and_imm(false, T1, gp(1), if sf { 63 } else { 31 });
        let skip = self.a.cbz_fwd(false, false, T1);
        match (i.op, s) {
            (Op::Shl, _) => self.a.lslv(sf, T2, a, T1),
            (Op::Shr, _) => self.a.lsrv(sf, T2, a, T1),
            (_, 8) | (_, 4) => self.a.asrv(sf, T2, a, T1),
            _ => {
                self.a.sxt(T2, a, s);
                self.a.asrv(false, T2, T2, T1);
            }
        }
        let kind = match i.op {
            Op::Shl => SHL,
            Op::Shr => SHR,
            _ => SAR,
        };
        // the store before the flags: the flags at a memory destination's fault are the ones
        // before the instruction (`a` is a copy, so a register destination may go first too)
        self.write(&d, s, T2);
        self.set_flags(live, kind, s, T2, a, Src::R(T1));
        if s == 4 && matches!(d, Operand::Gpr { .. }) {
            // a zero count still zero-extends a 32-bit register
            let done = self.a.bcond_fwd(Cond::Al);
            let here = self.a.pos();
            self.a.fix_bcond(skip, here);
            self.write(&d, 4, a);
            let here = self.a.pos();
            self.a.fix_bcond(done, here);
        } else {
            let here = self.a.pos();
            self.a.fix_bcond(skip, here);
        }
        self.known = None;
        self.nzcv = None;
    }

    /// SHLD / SHRD at 32 and 64 bits by an immediate or CL (crate::interp's semantics: SHLD's
    /// flags are SHL's of the destination, SHRD's CF/OF go to the interpreter when live).
    /// One game's i386 code ran 0.1 M per second through the helper. False: not handled.
    fn shld(&mut self, i: &Inst, live: u64) -> bool {
        let s = i.size;
        let sf = s == 8;
        let bits = 8 * s as u32;
        let [d, src, third] = i.ops;
        let left = i.op == Op::Shld;
        // SHRD with OF read: the interpreter (its OF is the sign change, no lazy kind's); CF
        // read: the SHR kind of the destination's old value (CF = its last bit shifted out,
        // SF/ZF/PF of the result, AF clear: crate::interp's SHRD; i386 games run
        // SHRD r32 with CF live, 3-5 K a run through the helper)
        // (Config::flag_inline: SHRD with OF read builds its RFLAGS inline, below; one game ran
        // 20 M a run in the interpreter, ALGO 1-flags.md)
        let shrd_of = !left && live & fl::OF != 0;
        if s < 4 || (shrd_of && !self.cfg.flag_inline) {
            return false;
        }
        // (the source is a 32/64-bit register, read in place: T1 stays free for the count,
        // which a memory destination's address, in AD and x17, must not take)
        let Operand::Gpr { num, size: 4 | 8 } = src else {
            return false;
        };
        let b = gp(num);
        let cmask: u32 = if sf { 63 } else { 31 };
        // (Config::shld_fast: flags dead, so a count of zero needs no branch: the source's part
        // is shifted by one and by bits-1-count, nothing for a count of zero; the result goes
        // straight into a register destination. A memory destination by CL keeps the branch:
        // a count of zero stores nothing)
        if self.cfg.shld_fast
            && live == 0
            && match third {
                Operand::Imm(c) => (c as u64 as u32) & cmask != 0,
                _ => matches!(d, Operand::Gpr { .. }),
            }
        {
            let a = self.read(&d, s, T0);
            let rd = match d {
                Operand::Gpr { num, .. } => gp(num),
                _ => T2,
            };
            match (third, left) {
                (Operand::Imm(c), true) => {
                    self.a.extr(sf, rd, a, b, bits - (c as u64 as u32 & cmask))
                }
                (Operand::Imm(c), false) => self.a.extr(sf, rd, b, a, c as u64 as u32 & cmask),
                (_, true) => {
                    let ok = self.a.eor_imm(false, T1, gp(1), cmask as u64);
                    debug_assert!(ok);
                    self.a.lslv(sf, T2, a, gp(1));
                    self.a.lsrv(sf, X16, b, T1);
                    self.a.orr_lsr(sf, rd, T2, X16, 1);
                }
                (_, false) => {
                    let ok = self.a.eor_imm(false, T1, gp(1), cmask as u64);
                    debug_assert!(ok);
                    self.a.lsrv(sf, T2, a, gp(1));
                    self.a.lslv(sf, X16, b, T1);
                    self.a.orr_lsl(sf, rd, T2, X16, 1);
                }
            }
            if rd == T2 {
                self.write(&d, s, T2);
            }
            self.nzcv = None;
            return true;
        }
        if live != 0 {
            self.fop_clear_if_dirty();
        }
        let a = self.read_copy(&d, s, T0);
        let reg32 = s == 4 && matches!(d, Operand::Gpr { .. });
        let mut skip = None;
        let imm = match third {
            Operand::Imm(c) => {
                let c = (c as u64 as u32) & cmask;
                if c == 0 {
                    if reg32 {
                        self.write(&d, 4, a); // a 32-bit destination is still zero-extended
                    }
                    return true;
                }
                Some(c)
            }
            _ => {
                self.a.and_imm(false, T1, gp(1), cmask as u64);
                skip = Some(self.a.cbz_fwd(false, false, T1));
                None
            }
        };
        match (imm, left) {
            (Some(c), true) => self.a.extr(sf, T2, a, b, bits - c),
            (Some(c), false) => self.a.extr(sf, T2, b, a, c),
            (None, true) => {
                self.a.lslv(sf, T2, a, T1);
                self.a.movz(false, X16, bits, 0);
                self.a.sub(true, X16, X16, T1);
                self.a.lsrv(sf, X16, b, X16);
                self.a.orr(sf, T2, T2, X16);
            }
            (None, false) => {
                self.a.lsrv(sf, T2, a, T1);
                self.a.movz(false, X16, bits, 0);
                self.a.sub(true, X16, X16, T1);
                self.a.lslv(sf, X16, b, X16);
                self.a.orr(sf, T2, T2, X16);
            }
        }
        // the store before the flags: the flags at a memory destination's fault are the ones
        // before the instruction (`a` is a copy, so a register destination may go first too)
        self.write(&d, s, T2);
        if live != 0 {
            let cnt = match imm {
                Some(c) => Src::I(c as u64),
                None => Src::R(T1),
            };
            if left {
                self.set_flags(live, SHL, s, T2, a, cnt);
            } else if shrd_of {
                self.shrd_rflags(a, imm, bits);
            } else if live & fl::CF != 0 {
                self.set_flags(live, SHR, s, T2, a, cnt);
            } else {
                self.set_flags(live, LOGIC, s, T2, T2, Src::I(0));
            }
        }
        if let Some(p) = skip {
            let done = self.a.bcond_fwd(Cond::Al);
            let here = self.a.pos();
            self.a.fix_bcond(p, here);
            if reg32 {
                self.write(&d, 4, a);
            }
            let here = self.a.pos();
            self.a.fix_bcond(done, here);
            self.known = None;
        }
        self.nzcv = None;
        true
    }

    /// SHRD's flags as crate::interp sets them, into the state's RFLAGS word (Config::flag_inline):
    /// CF = the destination's last bit shifted out, OF = the sign change (result XOR the old
    /// destination `a`, top bit), ZF/SF/PF of the result in T2, AF clear; the count is `imm`
    /// or T1 (1..bits-1 or bits-1 masked: never 0 here). FOP is then MATERIALIZED. Clobbers AD,
    /// X16, X17 and NZCV.
    fn shrd_rflags(&mut self, a: R, imm: Option<u32>, bits: u32) {
        let k = self.a.tag(cause::FLAGS);
        let sf = bits == 64;
        self.a.ldr_uoff(8, AD, ST, off::RFLAGS);
        self.a.mov_imm(true, X17, fl::ARITH);
        self.a.bic(true, AD, AD, X17);
        match imm {
            Some(c) => self.a.ubfx(true, X17, a, c - 1, 1),
            None => {
                self.a.sub_imm(true, X17, T1, 1);
                self.a.lsrv(sf, X17, a, X17);
                let ok = self.a.and_imm(false, X17, X17, 1);
                debug_assert!(ok);
            }
        }
        self.a.orr(true, AD, AD, X17);
        self.a.cmp_imm(sf, T2, 0);
        self.a.mrs_nzcv(X16);
        // Z and N (bits 30 and 31) are ZF and SF (bits 6 and 7)
        self.a.lsr_imm(true, X17, X16, 30);
        self.a.bfi(true, AD, X17, 6, 2);
        self.a.eor(true, X17, T2, a);
        self.a.ubfx(true, X17, X17, bits - 1, 1);
        self.a.bfi(true, AD, X17, 11, 1);
        self.parity_of(T2);
        self.a.orr_lsl(true, AD, AD, X17, 2);
        self.a.str_uoff(8, AD, ST, off::RFLAGS);
        self.a.movz(true, FOP, MATERIALIZED as u32, 0);
        self.fop_stale = false;
        self.known = Some((MATERIALIZED, 0));
        self.a.untag(k);
    }

    /// X17 = CF (0 or 1) from the lazy flags, inline; false when the producer is one this does
    /// not cover (the caller uses the helper). Clobbers X16, X17 and AD.
    fn cf_value_body(&mut self) -> bool {
        match self.known {
            Some((NZCV, _)) => {
                // (C, bit 29, is NOT CF)
                self.a.ubfx(true, X17, FS2, 29, 1);
                let ok = self.a.eor_imm(false, X17, X17, 1);
                debug_assert!(ok);
                true
            }
            Some((MATERIALIZED | INC | DEC, _)) => {
                self.a.ldr_uoff(8, X17, ST, off::RFLAGS);
                self.a.and_imm(false, X17, X17, 1);
                true
            }
            Some((kind @ (ADC | SBB | SHL | SHR | SAR), size)) => {
                self.cf_of_kind(kind, size);
                true
            }
            Some(_) => false,
            None => {
                self.cf_dynamic();
                true
            }
        }
    }

    /// X17 = CF of a lazy record of `kind` (ADC, SBB, SHL, SHR or SAR) at `size`, inline.
    /// Clobbers X16, X17 and AD.
    fn cf_of_kind(&mut self, kind: u64, size: u8) {
        match kind {
            ADC | SBB => self.cf_carry_chain(kind == ADC, size),
            _ => cf_of_kind_words(&mut self.a, kind, size),
        }
    }

    /// [`Tr::cf_value_body`] under cause flags (x86-emulator.md 10.46).
    fn cf_value(&mut self) -> bool {
        let k = self.a.tag(cause::FLAGS);
        let r = self.cf_value_body();
        self.a.untag(k);
        r
    }

    /// CF of ADC (`adc`) / SBB at `size`: ADC a < r... with the carry-in recovered from the
    /// result (crate::flags): r < a || (cin && r == a); SBB: a < b || (cin && a == b).
    fn cf_carry_chain_body(&mut self, adc: bool, size: u8) {
        cf_carry_chain_words(&mut self.a, adc, size);
    }

    /// [`Tr::cf_carry_chain_body`] under cause flags (x86-emulator.md 10.46).
    fn cf_carry_chain(&mut self, adc: bool, size: u8) {
        let k = self.a.tag(cause::FLAGS);
        self.cf_carry_chain_body(adc, size);
        self.a.untag(k);
    }

    /// X17 = CF for a producer known only at run time: dispatch on the kind in FOP (the
    /// common ones inline, the rest through the evaluator).
    /// Materialize MUL / IMUL flags (crate::interp's `mul_flags`): CF = OF = X17 (0 / 1), SF,
    /// ZF and PF of the low result `lo` at `size`, AF clear. Clobbers AD, X16, X17.
    fn mul_flags_body(&mut self, lo: R, size: u8) {
        self.a.mov(true, AD, X17);
        self.a.orr_lsl(true, AD, AD, X17, 11);
        if size == 8 {
            self.a.cmp_imm(true, lo, 0);
        } else {
            self.a.lsl_imm(true, X16, lo, 64 - 8 * size as u32);
            self.a.cmp_imm(true, X16, 0);
        }
        self.a.cset(false, X17, Cond::Eq);
        self.a.orr_lsl(true, AD, AD, X17, 6);
        self.a.cset(false, X17, Cond::Mi);
        self.a.orr_lsl(true, AD, AD, X17, 7);
        self.a.and_imm(false, X17, lo, 0xff);
        self.a.eor_lsr(false, X17, X17, X17, 4);
        self.a.eor_lsr(false, X17, X17, X17, 2);
        self.a.eor_lsr(false, X17, X17, X17, 1);
        self.a.and_imm(false, X17, X17, 1);
        self.a.eor_imm(false, X17, X17, 1);
        self.a.orr_lsl(true, AD, AD, X17, 2);
        self.a.ldr_uoff(8, X16, ST, off::RFLAGS);
        self.a.mov_imm(
            true,
            X17,
            fl::CF | fl::PF | fl::AF | fl::ZF | fl::SF | fl::OF,
        );
        self.a.bic(true, X16, X16, X17);
        self.a.orr(true, X16, X16, AD);
        self.a.str_uoff(8, X16, ST, off::RFLAGS);
        self.a.movz(true, FOP, MATERIALIZED as u32, 0);
        self.fop_stale = false;
        self.known = Some((MATERIALIZED, 0));
        self.nzcv = None;
    }

    /// [`Tr::mul_flags_body`] under cause flags (x86-emulator.md 10.46).
    fn mul_flags(&mut self, lo: R, size: u8) {
        let k = self.a.tag(cause::FLAGS);
        self.mul_flags_body(lo, size);
        self.a.untag(k);
    }

    /// MOVS / STOS / LODS, with or without REP, in either direction (DF from the state's
    /// RFLAGS at run time): one element per iteration with RSI/RDI/RCX advanced as it goes,
    /// so a fault leaves the registers where x86 leaves them and the instruction restarts from
    /// there (crate::interp::string_op's semantics; one game's i386 code ran ~0.5 M REP MOVSD per
    /// second through the helper; a program's backward copy (DF set)
    /// 0.38 M per run). Fast-string stores are ordered only against the code around
    /// them: a full barrier on each side where generated code emulates TSO.
    fn string_op(&mut self, addr: u64, i: &Inst) {
        if self.bulk_string(i) {
            return self.string_bulk_op(addr, i);
        }
        self.a.ldr_uoff(8, X16, ST, off::RFLAGS);
        let fwd = self.a.tbz_fwd(false, X16, 10);
        self.string_loop(i, true);
        let to_done = self.a.bcond_fwd(Cond::Al);
        let here = self.a.pos();
        self.a.fix_tbz(fwd, here);
        self.string_loop(i, false);
        let here = self.a.pos();
        self.a.fix_bcond(to_done, here);
    }

    /// Advance string register `r` by one element of `s` bytes (backward: DF = 1).
    fn string_step(&mut self, r: R, s: u8, back: bool) {
        if back {
            self.a.sub_imm(true, r, r, s as u32);
        } else {
            self.a.add_imm(true, r, r, s as u32);
        }
    }

    fn string_loop(&mut self, i: &Inst, back: bool) {
        let s = i.size;
        let rep = i.rep != Rep::None;
        let (rsi, rdi, rcx) = (gp(6), gp(7), gp(1));
        let fence = !matches!(self.cfg.tso, Tso::None | Tso::Hardware);
        let mut skip = None;
        if rep {
            skip = Some(self.a.cbz_fwd(true, false, rcx));
        }
        if fence {
            self.a.dmb_ish();
        }
        let chunk = (rep && !back && self.cfg.rep_chunk && !self.cfg.single_step)
            .then(|| self.string_chunks(i))
            .flatten();
        let top = self.a.pos();
        if let Some((to_top, _)) = &chunk {
            for &p in to_top {
                self.a.fix_bcond(p, top);
            }
        }
        match i.op {
            Op::Movs => {
                self.a.ldr_uoff(s, X16, rsi, 0);
                self.a.str_uoff(s, X16, rdi, 0);
                self.string_step(rsi, s, back);
                self.string_step(rdi, s, back);
            }
            Op::Lods => {
                self.a.ldr_uoff(s, X16, rsi, 0);
                self.write(&Operand::Gpr { num: 0, size: s }, s, X16);
                self.string_step(rsi, s, back);
            }
            _ => {
                self.a.str_uoff(s, gp(0), rdi, 0);
                self.string_step(rdi, s, back);
            }
        }
        if rep {
            self.a.sub_imm(true, rcx, rcx, 1);
            let p = self.a.cbz_fwd(true, true, rcx);
            self.a.fix_bcond(p, top);
        }
        if let Some((_, done)) = chunk {
            let here = self.a.pos();
            self.a.fix_bcond(done, here);
        }
        if fence {
            self.a.dmb_ish();
        }
        let here = self.a.pos();
        if let Some(p) = skip {
            self.a.fix_bcond(p, here);
        }
    }

    /// `Config::rep_chunk` (27x REP MOVSB gap): a forward REP
    /// MOVS / STOS (RCX non-zero) moves 64 bytes per iteration while at least 64 remain, then
    /// the element loop finishes. Each chunk loads all it reads before it stores and advances
    /// RSI/RDI/RCX only after its stores, so a fault restarts the instruction at the chunk's
    /// start with the bytes before it done (x86 would report a point inside the chunk; storing
    /// the same bytes again is the same result). MOVS takes the chunks only when source and
    /// destination are 64 bytes or more apart, so no store of a chunk changes what it or
    /// a restart reads (and an overlapping forward copy keeps x86's element-by-element
    /// result). No flags are touched. Returns the branches to the element loop and the one
    /// past it (RCX became zero); None for other forms.
    fn string_chunks(&mut self, i: &Inst) -> Option<(Vec<usize>, usize)> {
        let s = i.size;
        if !matches!(i.op, Op::Movs | Op::Stos) || !matches!(s, 1 | 2 | 4 | 8) {
            return None;
        }
        let (rsi, rdi, rcx) = (gp(6), gp(7), gp(1));
        let mut to_top = Vec::new();
        if i.op == Op::Movs {
            // |RDI - RSI| < 64 (64 too): (RDI - RSI + 63) >> 7 == 0
            self.a.sub(true, X16, rdi, rsi);
            self.a.add_imm(true, X16, X16, 63);
            self.a.lsr_imm(true, X16, X16, 7);
            to_top.push(self.a.cbz_fwd(true, false, X16));
        } else {
            match s {
                1 => self.a.dup_w(0, VT, gp(0)),
                2 => self.a.dup_w(1, VT, gp(0)),
                _ => self.a.dup_gpr(s == 8, VT, gp(0)),
            }
        }
        let head = self.a.pos();
        self.a.lsr_imm(true, X16, rcx, 6 - s.trailing_zeros());
        to_top.push(self.a.cbz_fwd(true, false, X16));
        if i.op == Op::Movs {
            self.a.ldp_q(VT, VB, rsi, 0);
            self.a.ldp_q(18, 19, rsi, 32);
            self.a.stp_q(VT, VB, rdi, 0);
            self.a.stp_q(18, 19, rdi, 32);
            self.a.add_imm(true, rsi, rsi, 64);
        } else {
            self.a.stp_q(VT, VT, rdi, 0);
            self.a.stp_q(VT, VT, rdi, 32);
        }
        self.a.add_imm(true, rdi, rdi, 64);
        self.a.sub_imm(true, rcx, rcx, 64 / s as u32);
        let done = self.a.cbz_fwd(true, false, rcx);
        let p = self.a.pos();
        self.a.b(p, head);
        Some((to_top, done))
    }

    /// Whether `Config::rep_bulk` translates `i`: REP MOVS / STOS of 1, 2, 4 or 8 bytes.
    fn bulk_string(&self, i: &Inst) -> bool {
        self.cfg.rep_bulk
            && !self.cfg.single_step
            && i.rep != Rep::None
            && matches!(i.op, Op::Movs | Op::Stos)
            && matches!(i.size, 1 | 2 | 4 | 8)
    }

    /// REP MOVS / STOS under `Config::rep_bulk` (OPT-REPSTR), laid out so the forward (DF = 0) bulk
    /// path runs with one taken branch: RCX = 0 skips everything (fences too), the backward
    /// form and both element loops (nearer than 64 bytes apart) lie after the forward one.
    /// Interruptible as on x86: a request pending stops it after a segment or
    /// [`REP_POLL_ELEMS`] elements, RCX/RSI/RDI there and RIP at `addr` ([`Tr::rep_poll`]).
    /// Only this path: a REP string still runs to its end without a look at a request in
    /// `Tr::string_loop` (REPBULK off, LODS), `Tr::cmps` (CMPS / SCAS), the interpreter (the
    /// address-size prefix and segment override forms, which never reach here, `interp_only`,
    /// single steps) and the run loop's SMC_STEP step of an instruction that wrote its own
    /// block; a tier-2 profile runs one in slices (tier2.rs `profile_step`).
    fn string_bulk_op(&mut self, addr: u64, i: &Inst) {
        let fence = !matches!(self.cfg.tso, Tso::None | Tso::Hardware);
        let rcx = gp(1);
        self.a.ldr_uoff(8, X16, ST, off::RFLAGS);
        let skip = self.a.cbz_fwd(true, false, rcx);
        if fence {
            self.a.dmb_ish();
        }
        let back = self.a.tbz_fwd(true, X16, 10);
        let (fwd_top, mut end) = self.string_bulk(addr, i, false);
        let here = self.a.pos();
        self.a.fix_tbz(back, here);
        let (back_top, done) = self.string_bulk(addr, i, true);
        end.extend(done);
        for (tops, back) in [(fwd_top, false), (back_top, true)] {
            if tops.is_empty() {
                continue;
            }
            let top = self.a.pos();
            for p in tops {
                self.a.fix_bcond(p, top);
            }
            self.string_element(addr, i, back, top);
            end.push(self.a.bcond_fwd(Cond::Al));
        }
        let here = self.a.pos();
        for p in end {
            self.a.fix_bcond(p, here);
        }
        if fence {
            self.a.dmb_ish();
        }
        let here = self.a.pos();
        self.a.fix_bcond(skip, here);
    }

    /// A REP string's stop check where its registers are x86's between two elements: a
    /// request pending (`CpuState::pending` byte 0, what block entries check) leaves through a
    /// [`FaultExit::Request`] exit with RIP at the instruction (`addr`), which restarts it from
    /// there after the run loop served the request. Clobbers X16.
    fn rep_poll(&mut self, addr: u64) {
        self.a.ldr_uoff(1, X16, ST, crate::state::off::PENDING);
        let p = self.a.cbz_fwd(false, true, X16);
        let fence = !matches!(self.cfg.tso, Tso::None | Tso::Hardware);
        self.faults.push((p, addr, FaultExit::Request(fence)));
    }

    /// One element of REP MOVS / STOS at `top`, back to it while RCX is non-zero, through
    /// [`Tr::rep_poll`] each time RCX reaches a multiple of [`REP_POLL_ELEMS`].
    fn string_element(&mut self, addr: u64, i: &Inst, back: bool, top: usize) {
        let s = i.size;
        let (rsi, rdi, rcx) = (gp(6), gp(7), gp(1));
        // two elements per iteration, each with x86's registers after it; the second's TST
        // ignores RCX's bit 0, so it meets a multiple of REP_POLL_ELEMS (or one more) whatever
        // the count's parity
        let mut out = Vec::new();
        for k in 0..2 {
            if i.op == Op::Movs {
                self.a.ldr_uoff(s, X16, rsi, 0);
                self.a.str_uoff(s, X16, rdi, 0);
                self.string_step(rsi, s, back);
            } else {
                self.a.str_uoff(s, gp(0), rdi, 0);
            }
            self.string_step(rdi, s, back);
            self.a.sub_imm(true, rcx, rcx, 1);
            if k == 0 {
                out.push(self.a.cbz_fwd(true, false, rcx));
            }
        }
        assert!(self.a.tst_imm(true, rcx, REP_POLL_ELEMS - 2));
        let p = self.a.pos();
        self.a.bcond(Cond::Ne, p, top);
        out.push(self.a.cbz_fwd(true, false, rcx));
        self.rep_poll(addr);
        let p = self.a.pos();
        self.a.b(p, top);
        let here = self.a.pos();
        for p in out {
            self.a.fix_bcond(p, here);
        }
    }

    /// `Config::rep_bulk` (OPT-REPSTR): REP MOVS / STOS (RCX non-zero) in segments, each the
    /// elements that lie wholly in one 4 KiB page of the source and one of the destination
    /// (and no more bytes than RDI and RSI are apart where a store could reach what is still to
    /// be read: backward, or forward with RSI above RDI). Inside a segment no access
    /// crosses a page and every page is first touched by the segment's first load or store, so a
    /// fault comes before anything of the segment is stored, with RSI/RDI/RCX at the segment's
    /// start: x86's registers (its first element is the faulting element) and x86's fault
    /// address (a backward segment stores its top element first). RSI/RDI/RCX move once per
    /// segment; the copy runs on scratch cursors (T0/T1): 64 bytes per iteration (LDP/STP q,
    /// loads before stores) and an overlapping last 64; under 64 bytes, overlapping first and
    /// last pieces (32, 16, 8, 4, 2 bytes; first, middle and last bytes). MOVS takes this path
    /// only when RDI and RSI are 64 bytes or more apart (a nearer copy keeps x86's element by
    /// element result in the element loop), which makes every load of a forward segment read
    /// what x86 reads; a backward segment overlaps nothing. An element across a page boundary
    /// is moved alone. No flags are touched; X16, X17, T0..T2, AD, VT, VB, v18 and v19 are
    /// clobbered. After each segment with RCX left non-zero, [`Tr::rep_poll`]: a request
    /// pending stops it there (never before its first segment, so each entry moves on). Returns
    /// the branches to the element loop and past the instruction.
    fn string_bulk(&mut self, addr: u64, i: &Inst, back: bool) -> (Vec<usize>, Vec<usize>) {
        let s = i.size;
        let lg = s.trailing_zeros();
        let movs = i.op == Op::Movs;
        let (rsi, rdi, rcx) = (gp(6), gp(7), gp(1));
        let mut to_top = Vec::new();
        let mut done = Vec::new();
        let mut joined = Vec::new();
        if movs {
            // |RDI - RSI| < 64: RDI - RSI + 63 < 127 (unsigned)
            self.a.sub(true, X16, rdi, rsi);
            self.a.add_imm(true, X16, X16, 63);
            self.a.cmp_imm(true, X16, 127);
            to_top.push(self.a.bcond_fwd(Cond::Lo));
        } else {
            match s {
                1 => self.a.dup_w(0, VT, gp(0)),
                2 => self.a.dup_w(1, VT, gp(0)),
                _ => self.a.dup_gpr(s == 8, VT, gp(0)),
            }
        }
        let seg = self.a.pos();
        // X16 = the elements the pages allow: forward, the bytes to the end of RDI's (and
        // RSI's) page; backward, the bytes from the page's start to the element's end
        if back {
            self.a.add_imm(true, X16, rdi, s as u32 - 1);
            self.a.and_imm(true, X16, X16, 0xfff);
            if movs {
                self.a.add_imm(true, X17, rsi, s as u32 - 1);
                self.a.and_imm(true, X17, X17, 0xfff);
                self.a.cmp(true, X16, X17);
                self.a.csel(true, X16, X16, X17, Cond::Lo);
            }
            self.a.add_imm(true, X16, X16, 1);
        } else {
            self.a.and_imm(true, X16, rdi, 0xfff);
            if movs {
                self.a.and_imm(true, X17, rsi, 0xfff);
                self.a.cmp(true, X16, X17);
                self.a.csel(true, X16, X16, X17, Cond::Hi);
            }
            self.a.eor_imm(true, X16, X16, 0xfff);
            if lg == 0 {
                // bytes: X17 = min(RCX, X16 + 1) at once (a byte never crosses a page)
                self.a.cmp(true, rcx, X16);
                self.a.csinc(true, X17, rcx, X16, Cond::Ls);
                if movs {
                    // no more than RSI is above RDI (below: no cap)
                    self.a.sub(true, AD, rsi, rdi);
                    self.a.cmp(true, X17, AD);
                    self.a.csel(true, X17, X17, AD, Cond::Lo);
                }
            } else {
                self.a.add_imm(true, X16, X16, 1);
            }
        }
        let bytes_fwd = lg == 0 && !back;
        if !bytes_fwd {
            if lg > 0 {
                self.a.lsr_imm(true, X16, X16, lg);
            }
            self.a.cmp(true, X16, rcx);
            self.a.csel(true, X16, X16, rcx, Cond::Lo);
        }
        if movs && !bytes_fwd {
            // no more elements than fit between RSI and RDI (forward: RSI above RDI): a
            // segment overlaps nothing it has stored, so it restarts from its start alike
            if back {
                self.a.cmp(true, rdi, rsi);
                self.a.sub(true, X17, rdi, rsi);
                self.a.sub(true, T2, rsi, rdi);
                self.a.csel(true, X17, X17, T2, Cond::Hs);
            } else {
                self.a.sub(true, X17, rsi, rdi);
            }
            self.a.lsr_imm(true, X17, X17, lg);
            self.a.cmp(true, X16, X17);
            self.a.csel(true, X16, X16, X17, Cond::Lo);
        }
        // X17 = the segment's bytes; (sb, db) = its lowest source / destination byte (an
        // element across a page boundary leaves X16 zero; a byte never does)
        let one = (lg > 0).then(|| self.a.cbz_fwd(true, false, X16));
        if !bytes_fwd {
            self.a.lsl_imm(true, X17, X16, lg);
        }
        let (sb, db) = if back {
            if movs {
                self.a.ldr_uoff(s, AD, rsi, 0);
                self.a.str_uoff(s, AD, rdi, 0);
                self.a.sub(true, T0, rsi, X17);
                self.a.add_imm(true, T0, T0, s as u32);
            } else {
                self.a.str_uoff(s, gp(0), rdi, 0);
            }
            self.a.sub(true, T1, rdi, X17);
            self.a.add_imm(true, T1, T1, s as u32);
            (T0, T1)
        } else {
            (rsi, rdi)
        };
        self.a.cmp_imm(true, X17, 64);
        let small = self.a.bcond_fwd(Cond::Lo);
        // 64 bytes per iteration while 64 remain (X16 = what remains - 64)
        if !back {
            if movs {
                self.a.mov(true, T0, rsi);
            }
            self.a.mov(true, T1, rdi);
        }
        self.a.sub_imm(true, X16, X17, 64);
        let lp = self.a.pos();
        if movs {
            self.a.ldp_q_post(VT, VB, T0, 64);
            self.a.ldp_q(18, 19, T0, -32);
            self.a.stp_q_post(VT, VB, T1, 64);
            self.a.stp_q(18, 19, T1, -32);
        } else {
            self.a.stp_q_post(VT, VT, T1, 64);
            self.a.stp_q(VT, VT, T1, -32);
        }
        self.a.subs_imm(true, X16, X16, 64);
        let p = self.a.pos();
        self.a.bcond(Cond::Hs, p, lp);
        // X16 + 64 bytes are left: the segment's last 64 bytes again (out of line)
        self.a.add_imm(true, AD, X16, 64);
        let tail = self.a.cbz_fwd(true, true, AD);
        // the segment is done: move the registers past it
        let fin = self.a.pos();
        for r in [rsi, rdi] {
            if r == rsi && !movs {
                continue;
            }
            if back {
                self.a.sub(true, r, r, X17);
            } else {
                self.a.add(true, r, r, X17);
            }
        }
        if lg > 0 {
            self.a.lsr_imm(true, X16, X17, lg);
            self.a.sub(true, rcx, rcx, X16);
        } else {
            self.a.sub(true, rcx, rcx, X17);
        }
        // the segment's end: x86's registers between two elements
        let next = self.a.pos();
        done.push(self.a.cbz_fwd(true, false, rcx));
        self.rep_poll(addr);
        let p = self.a.pos();
        self.a.b(p, seg);
        let here = self.a.pos();
        self.a.fix_bcond(tail, here);
        if movs {
            self.a.add(true, T0, T0, X16);
            self.a.ldp_q(VT, VB, T0, 0);
            self.a.ldp_q(18, 19, T0, 32);
        }
        self.a.add(true, T1, T1, X16);
        if movs {
            self.a.stp_q(VT, VB, T1, 0);
            self.a.stp_q(18, 19, T1, 32);
        } else {
            self.a.stp_q(VT, VT, T1, 0);
            self.a.stp_q(VT, VT, T1, 32);
        }
        joined.push(self.a.bcond_fwd(Cond::Al));
        // under 64 bytes: a first and a last piece of the largest size that fits
        let here = self.a.pos();
        self.a.fix_bcond(small, here);
        for k in (lg.max(2)..=5).rev() {
            let n = 1u32 << k;
            let next = (k > lg).then(|| self.a.tbz_fwd(false, X17, k));
            let (a, b) = (VT, if movs { VB } else { VT });
            if movs {
                match n {
                    32 => self.a.ldp_q(VT, VB, sb, 0),
                    16 => self.a.vldr(16, VT, sb, 0),
                    _ => self.a.ldr_uoff(n as u8, X16, sb, 0),
                }
                self.a.add(true, AD, sb, X17);
                match n {
                    32 => self.a.ldp_q(18, 19, AD, -32),
                    16 => self.a.vldur(16, VB, AD, -16),
                    _ => self.a.ldur(n as u8, T2, AD, -(n as i32)),
                }
            }
            match n {
                32 => self.a.stp_q(a, b, db, 0),
                16 => self.a.vstr(16, a, db, 0),
                _ if movs => self.a.str_uoff(n as u8, X16, db, 0),
                _ => self.a.vstr(n as u8, VT, db, 0),
            }
            self.a.add(true, AD, db, X17);
            match n {
                32 if movs => self.a.stp_q(18, 19, AD, -32),
                32 => self.a.stp_q(VT, VT, AD, -32),
                16 => self.a.vstur(16, b, AD, -16),
                _ if movs => self.a.stur(n as u8, T2, AD, -(n as i32)),
                _ => self.a.vstur(n as u8, VT, AD, -(n as i32)),
            }
            joined.push(self.a.bcond_fwd(Cond::Al));
            if let Some(p) = next {
                let here = self.a.pos();
                self.a.fix_tbz(p, here);
            }
        }
        // 1 to 3 bytes (MOVSB / STOSB) or one word (MOVSW / STOSW)
        if lg == 1 {
            if movs {
                self.a.ldr_uoff(2, X16, sb, 0);
                self.a.str_uoff(2, X16, db, 0);
            } else {
                self.a.str_uoff(2, gp(0), db, 0);
            }
            joined.push(self.a.bcond_fwd(Cond::Al));
        } else if lg == 0 {
            self.a.lsr_imm(true, T2, X17, 1);
            if movs {
                self.a.ldr_uoff(1, X16, sb, 0);
                self.a.add(true, AD, sb, X17);
                self.a.ldur(1, AD, AD, -1);
                self.a.ldr_reg(1, T2, sb, T2, false);
                self.a.str_uoff(1, X16, db, 0);
                self.a.add(true, X16, db, X17);
                self.a.stur(1, AD, X16, -1);
                self.a.lsr_imm(true, X16, X17, 1);
                self.a.str_reg(1, T2, db, X16, false);
            } else {
                self.a.str_uoff(1, gp(0), db, 0);
                self.a.add(true, AD, db, X17);
                self.a.stur(1, gp(0), AD, -1);
                self.a.str_reg(1, gp(0), db, T2, false);
            }
            joined.push(self.a.bcond_fwd(Cond::Al));
        }
        for p in joined {
            self.a.fix_bcond(p, fin);
        }
        // an element across a page boundary, alone
        let Some(one) = one else {
            return (to_top, done);
        };
        let here = self.a.pos();
        self.a.fix_bcond(one, here);
        if movs {
            self.a.ldr_uoff(s, X16, rsi, 0);
            self.a.str_uoff(s, X16, rdi, 0);
            self.string_step(rsi, s, back);
        } else {
            self.a.str_uoff(s, gp(0), rdi, 0);
        }
        self.string_step(rdi, s, back);
        self.a.sub_imm(true, rcx, rcx, 1);
        let p = self.a.pos();
        self.a.b(p, next);
        (to_top, done)
    }

    /// CMPS / SCAS (the accumulator against [RDI]), with or without REPE/REPNE, in either
    /// direction: one element per iteration with RSI/RDI/RCX advanced as it goes (a fault
    /// restarts the instruction from there, as for MOVS); the flags are those of the last
    /// comparison ([RSI] - [RDI]), and a REP form with RCX = 0 leaves them alone. Lazy flags
    /// are stored whether or not they look live (flag_rw: a REP form may not write them).
    fn cmps(&mut self, _addr: u64, i: &Inst) {
        self.a.ldr_uoff(8, X16, ST, off::RFLAGS);
        let fwd = self.a.tbz_fwd(false, X16, 10);
        self.cmps_loop(i, true);
        let to_done = self.a.bcond_fwd(Cond::Al);
        let here = self.a.pos();
        self.a.fix_tbz(fwd, here);
        self.cmps_loop(i, false);
        let here = self.a.pos();
        self.a.fix_bcond(to_done, here);
        self.known = None;
        self.nzcv = None;
    }

    fn cmps_loop(&mut self, i: &Inst, back: bool) {
        let s = i.size;
        let (rsi, rdi, rcx) = (gp(6), gp(7), gp(1));
        let fence = !matches!(self.cfg.tso, Tso::None | Tso::Hardware);
        let mut skip = None;
        if i.rep != Rep::None {
            self.fop_clear_if_dirty();
            skip = Some(self.a.cbz_fwd(true, false, rcx));
        }
        if fence {
            self.a.dmb_ish();
        }
        let scas = i.op == Op::Scas;
        if scas {
            // the accumulator at the operand size, zero-extended as the loads are
            match s {
                8 => self.a.mov(true, X16, gp(0)),
                _ => self.a.uxt(X16, gp(0), s),
            }
        }
        let top = self.a.pos();
        // both operands are read before either pointer moves: the read of [RDI] can fault,
        // and the instruction is then run again from the registers of that moment
        if !scas {
            self.a.ldr_uoff(s, X16, rsi, 0);
        }
        self.a.ldr_uoff(s, X17, rdi, 0);
        if !scas {
            self.string_step(rsi, s, back);
        }
        self.string_step(rdi, s, back);
        let mut out = None;
        // Config::fault_flags: a REP form writes the flag record in each iteration, after both
        // reads, so a fault in a later iteration shows the last completed comparison's flags
        let each = self.cfg.fault_flags && i.rep != Rep::None;
        if each {
            self.cmps_record(s);
        }
        if i.rep != Rep::None {
            self.a.sub_imm(true, rcx, rcx, 1);
            out = Some(self.a.cbz_fwd(true, false, rcx));
            self.a.cmp(true, X16, X17);
            let c = if i.rep == Rep::Rep {
                Cond::Eq
            } else {
                Cond::Ne
            };
            let from = self.a.pos();
            self.a.bcond(c, from, top);
        }
        if let Some(p) = out {
            let here = self.a.pos();
            self.a.fix_bcond(p, here);
        }
        if fence {
            self.a.dmb_ish();
        }
        if !each {
            self.cmps_record(s);
        }
        let here = self.a.pos();
        if let Some(p) = skip {
            self.a.fix_bcond(p, here);
        } else {
            self.fop_stale = false;
        }
    }

    /// The flag record of one CMPS/SCAS comparison: X16 - X17 at `s` bytes.
    fn cmps_record(&mut self, s: u8) {
        self.a.movz(true, FOP, flag_op(SUB, s) as u32, 0);
        self.a.sub(true, FRES, X16, X17);
        if s < 8 {
            self.a.uxt(FRES, FRES, s);
        }
        self.a.mov(true, FS1, X16);
        self.a.mov(true, FS2, X17);
    }

    /// CMPXCHG8B m64 (locked or not) as one CASAL when the operand is 8-byte aligned (else
    /// the interpreter, whose `mem::cas` handles split operands): EDX:EAX against the
    /// memory, ECX:EBX stored on a match, EDX:EAX loaded otherwise; only ZF changes, so other
    /// live flags are materialized first. The coverage baseline's Cmpxchg8b16/8.
    fn cmpxchg8b(&mut self, addr: u64, i: &Inst, live: u64) {
        let Operand::Mem(m) = i.ops[0] else {
            return self.helper_inst(addr, i);
        };
        let others = live & !fl::ZF != 0;
        if others {
            self.materialize_flags(2);
        }
        let (b, off) = self.mem_addr(&m);
        let r = self.fold(b, off);
        let stale0 = self.fop_stale;
        self.a.mov(true, X16, r);
        self.a.tst_imm(true, X16, 7);
        let mis = self.a.bcond_fwd(Cond::Ne);
        self.a.mov(false, T0, gp(0));
        self.a.orr_lsl(true, T0, T0, gp(2), 32);
        self.a.mov(false, T1, gp(3));
        self.a.orr_lsl(true, T1, T1, gp(1), 32);
        self.a.mov(true, X17, T0);
        self.a.casal(8, X17, T1, X16);
        self.a.cmp(true, X17, T0);
        self.a.cset(false, T2, Cond::Eq);
        let same = self.a.bcond_fwd(Cond::Eq);
        self.a.mov(false, gp(0), X17);
        self.a.lsr_imm(true, gp(2), X17, 32);
        let here = self.a.pos();
        self.a.fix_bcond(same, here);
        if others {
            self.a.ldr_uoff(8, X16, ST, off::RFLAGS);
            self.a.bfi(true, X16, T2, 6, 1);
            self.a.str_uoff(8, X16, ST, off::RFLAGS);
            self.a.movz(true, FOP, MATERIALIZED as u32, 0);
            self.fop_stale = false;
        } else if live != 0 {
            // ZF alone: a logic result that is zero exactly on a match
            self.a.eor_imm(false, T2, T2, 1);
            self.set_flags(live, LOGIC, 4, T2, T2, Src::R(T2));
        }
        let aligned_stale = self.fop_stale;
        let done = self.a.bcond_fwd(Cond::Al);
        let here = self.a.pos();
        self.a.fix_bcond(mis, here);
        self.fop_stale = stale0;
        self.helper_inst(addr, i);
        let here = self.a.pos();
        self.a.fix_bcond(done, here);
        self.fop_stale |= aligned_stale;
        self.known = None;
        self.nzcv = None;
    }

    /// CMPXCHG16B m128 (locked or not) as one CASPAL; a misaligned operand raises #GP as x86
    /// and the interpreter do (Tr::align_check's exact fault exit): RDX:RAX against
    /// the memory, RCX:RBX stored on a match, RDX:RAX loaded otherwise (the old value equals
    /// RDX:RAX on a match, so both are written unconditionally); only ZF changes. Other live
    /// flags: under NZCV-CARRIER they stay in (or go into) the carrier's record form and ZF is
    /// set in it with CMP/CCMP/RMIF (FEX's CmpPairZ, plan-cx16.md), with no RFLAGS round trip;
    /// otherwise they are materialized first. CASPAL is acquire + release, as the other locked
    /// forms' LSE atomics ([`Tr::atomic`]). One x64 game ran 11.7 M CMPXCHG16B per
    /// 100 s through the helper (docs/compat/games-steam.md).
    fn cmpxchg16b(&mut self, addr: u64, i: &Inst, live: u64) {
        let Operand::Mem(m) = i.ops[0] else {
            return self.helper_inst(addr, i);
        };
        let others = live & !fl::ZF != 0;
        // NZCV-CARRIER: other live flags go into the carrier's record form (FS2 = NZCV, FRES and
        // FS1 the PF and AF sources) instead of RFLAGS, and ZF goes into it as FEX's CmpPairZ
        // does (CMP, CCMP, then RMIF puts N, C and V back)
        let carrier = others && self.carrier;
        if carrier {
            let is_record = self.known.is_some_and(|k| k.0 == NZCV)
                && self.f2.is_none()
                && self.exit_rec.is_none()
                && self.cform.is_none()
                && !self.carried;
            if !is_record {
                self.carrier_out(None);
                self.carrier_save();
            }
        } else if others {
            self.materialize_flags(5);
        }
        // the address register is AD or a guest register: never one of the pairs below
        let (b, off) = self.mem_addr(&m);
        let r = self.fold(b, off);
        self.align_check(r, addr);
        // compare pair x16:x17 = RAX:RDX (low quadword first), new pair x10:x11 = RBX:RCX
        self.a.mov(true, X16, gp(0));
        self.a.mov(true, X17, gp(2));
        self.a.mov(true, T1, gp(3));
        self.a.mov(true, T2, gp(1));
        self.a.caspal(X16, T1, r);
        if carrier {
            self.a.cmp(true, X16, gp(0));
            self.a.ccmp(true, X17, gp(2), 0, Cond::Eq);
            self.a.rmif(FS2, 28, 0b1011);
            self.a.mrs_nzcv(FS2);
        } else if others {
            self.a.eor(true, T1, X16, gp(0));
            self.a.eor(true, T2, X17, gp(2));
            self.a.orr(true, T1, T1, T2);
            self.a.cmp_imm(true, T1, 0);
            self.a.cset(false, T2, Cond::Eq);
            self.a.ldr_uoff(8, T1, ST, off::RFLAGS);
            self.a.bfi(true, T1, T2, 6, 1);
            self.a.str_uoff(8, T1, ST, off::RFLAGS);
            self.a.movz(true, FOP, MATERIALIZED as u32, 0);
        } else if live != 0 {
            // ZF alone: a logic result that is zero exactly on a match
            self.a.eor(true, T1, X16, gp(0));
            self.a.eor(true, T2, X17, gp(2));
            self.a.orr(true, T1, T1, T2);
            self.set_flags(live, LOGIC, 8, T1, T1, Src::R(T1));
        }
        self.a.mov(true, gp(0), X16);
        self.a.mov(true, gp(2), X17);
        if carrier {
            self.known = Some((NZCV, 8));
            self.nzcv_live_from = None;
            self.nzcv = Some(NZCV);
            self.nz_cur = None;
        } else if others {
            self.known = Some((MATERIALIZED, 0));
            self.fop_stale = false;
            self.nzcv_live_from = None;
            self.nzcv = None;
            self.nz_cur = None;
        }
    }

    /// BSF / BSR r16/r32/r64, r/m (crate::interp's semantics: a zero source sets ZF and leaves
    /// the destination alone; otherwise the bit index and ZF clear; the other flags kept).
    /// With ZF the only live flag it is a logic result's ZF (the source); otherwise the other
    /// flags are materialized first and ZF goes into RFLAGS. One game's i386 code ran 4.6 M
    /// BSR r16 per minute through the helper (docs/compat/games-steam.md).
    /// Config::flag_inline: CF/OF/SF/AF/PF, which Intel leaves undefined, are defined as a TEST
    /// of the source's (CF = OF = AF = 0, SF and PF of the source) instead of kept, so the
    /// flags are always the source's logic record.
    fn bit_scan(&mut self, i: &Inst, live: u64) {
        let s = i.size;
        let sf = s == 8;
        let [d, src, _] = i.ops;
        let others = live & !fl::ZF != 0 && !self.cfg.flag_inline;
        if others {
            self.materialize_flags(6);
        }
        // the source zero-extended (16-bit sources into T0; a 32/64-bit one read where it is, as
        // the W/X ops and the record's zero-extension take it), copied when it is the
        // destination, which the CSEL writes before the record reads the source
        let v = match self.read(&src, s, T0) {
            r if Self::dst_reg(&d) == Some(r) => {
                self.a.mov(sf, T0, r);
                T0
            }
            r => r,
        };
        if i.op == Op::Bsf {
            self.a.rbit(sf, X16, v);
            self.a.clz(sf, X16, X16);
        } else {
            // (31 - clz = clz ^ 31 for clz in 0..31, 63 likewise; a zero source's 32 or 64
            // goes unused)
            self.a.clz(sf, X16, v);
            assert!(self.a.eor_imm(true, X16, X16, if sf { 63 } else { 31 }));
        }
        // source 0: destination unchanged (as the interpreter and hardware do); NZCV then
        // holds the source's compare with 0 (ZF)
        if let Some(rd) = Self::dst_reg(&d) {
            self.a.cmp_imm(sf, v, 0);
            self.a.csel(true, rd, X16, rd, Cond::Ne);
        } else {
            let zero = self.a.cbz_fwd(sf, false, v);
            self.write(&d, s, X16);
            let here = self.a.pos();
            self.a.fix_bcond(zero, here);
            if others {
                self.a.cmp_imm(sf, v, 0);
            }
        }
        if others {
            self.a.ldr_uoff(8, T1, ST, off::RFLAGS);
            self.a.cset(false, X17, Cond::Eq);
            self.a.bfi(true, T1, X17, 6, 1);
            self.a.str_uoff(8, T1, ST, off::RFLAGS);
            self.a.movz(true, FOP, MATERIALIZED as u32, 0);
            self.fop_stale = false;
            self.known = Some((MATERIALIZED, 0));
        } else {
            self.set_flags(live, LOGIC, s, v, v, Src::R(v));
        }
        self.nzcv = None;
    }

    /// TZCNT / LZCNT (`lz`) r32/r64, r/m (crate::interp's semantics: the operand width for 0;
    /// CF = source zero, ZF = result zero, the other flags kept). One game's i386 code ran
    /// 0.15 M TZCNT m32 per second through the helper; a renderer 65 K LZCNT (10.35).
    /// Config::flag_inline: SF/OF/AF/PF, which Intel leaves undefined, are defined instead of
    /// kept (FEX's rule): OF = AF = 0, SF of the result (always 0: a count is at most the
    /// width), PF of the result's low byte; no materialization of the previous producer
    /// (one game: 198 M helper calls a run, ALGO 1-flags.md).
    fn tzcnt(&mut self, i: &Inst, live: u64, lz: bool) {
        let s = i.size;
        let sf = s == 8;
        let [d, src, _] = i.ops;
        let define = self.cfg.flag_inline;
        if !define && live & !(fl::CF | fl::ZF) != 0 {
            self.materialize_flags(3);
        }
        if live == 0 && self.cfg.int_fast {
            // Config::int_fast: no flag needs the source, so it is read in place and the
            // count lands in a 32/64-bit destination directly
            let v = self.read(&src, s, T0);
            let r = match d {
                Operand::Gpr { num, size: 4 | 8 } => gp(num),
                _ => X16,
            };
            if lz {
                self.a.clz(sf, r, v);
            } else {
                self.a.rbit(sf, r, v);
                self.a.clz(sf, r, r);
            }
            if r == X16 {
                self.write(&d, s, X16);
            }
            self.nzcv = None;
            return;
        }
        let v = self.read_copy(&src, s, T0);
        if lz {
            self.a.clz(sf, X16, v);
        } else {
            self.a.rbit(sf, X16, v);
            self.a.clz(sf, X16, X16);
        }
        if live != 0 {
            self.a.ldr_uoff(8, T1, ST, off::RFLAGS);
            self.a
                .mov_imm(true, X17, if define { fl::ARITH } else { fl::CF | fl::ZF });
            self.a.bic(true, T1, T1, X17);
            self.a.cmp_imm(sf, v, 0);
            self.a.cset(false, X17, Cond::Eq);
            self.a.orr(true, T1, T1, X17);
            self.a.cmp_imm(sf, X16, 0);
            self.a.cset(false, X17, Cond::Eq);
            self.a.orr_lsl(true, T1, T1, X17, 6);
            if define && live & fl::PF != 0 {
                self.parity_of(X16);
                self.a.orr_lsl(true, T1, T1, X17, 2);
            }
            self.a.str_uoff(8, T1, ST, off::RFLAGS);
            self.a.movz(true, FOP, MATERIALIZED as u32, 0);
            self.fop_stale = false;
            self.known = Some((MATERIALIZED, 0));
        }
        self.write(&d, s, X16);
        self.nzcv = None;
    }

    /// POPCNT: CNT of the source's bytes, summed by ADDV; ZF when the source is zero, the
    /// other arithmetic flags clear (a renderer: 0.2 M of r32 through the helper, x86-emulator.md
    /// 10.33).
    fn popcnt(&mut self, i: &Inst, live: u64) {
        let s = i.size;
        let [d, src, _] = i.ops;
        if live == 0 && self.cfg.int_fast {
            // Config::int_fast: no flag needs the source: read in place (a 32-bit FMOV zeroes
            // the upper word a 32-bit register's host register may hold), the count straight
            // into a 32/64-bit destination
            let v = self.read(&src, s, T0);
            self.a.fmov_to_fp(s == 8, VT, v);
            self.a.cnt_8b(VT, VT);
            self.a.addv_8b(VT, VT);
            match d {
                Operand::Gpr { num, size: 4 | 8 } => self.a.fmov_from_fp(false, gp(num), VT),
                _ => {
                    self.a.fmov_from_fp(false, X16, VT);
                    self.write(&d, s, X16);
                }
            }
            self.nzcv = None;
            return;
        }
        // (a copy: the destination may be the source, whose value the flags need)
        let v = self.read_copy(&src, s, T0);
        self.a.fmov_to_fp(true, VT, v);
        self.a.cnt_8b(VT, VT);
        self.a.addv_8b(VT, VT);
        self.a.fmov_from_fp(false, X16, VT);
        if live != 0 {
            self.zc_flags(v, None);
        }
        self.write(&d, s, X16);
        self.nzcv = None;
    }

    /// PTEST / VPTEST (`k` 0) and VTESTPS / VTESTPD (`k` 4 / 8: only each lane's sign bit
    /// counts): ZF when `a` AND `b` is zero, CF when `b` AND NOT `a` is zero, over the low
    /// halves and, for 256 bits, the upper ones (`hi`: a1, b1); the other arithmetic flags
    /// clear. Nothing is emitted when no flag is live. Scratch v18..v20.
    pub(super) fn ptest_flags(&mut self, k: u8, a0: V, b0: V, hi: Option<(V, V)>, live: u64) {
        if live == 0 {
            return;
        }
        self.a.vand(18, a0, b0);
        self.a.vbic(19, b0, a0);
        if let Some((a1, b1)) = hi {
            self.a.vand(20, a1, b1);
            self.a.vorr(18, 18, 20);
            self.a.vbic(20, b1, a1);
            self.a.vorr(19, 19, 20);
        }
        if k != 0 {
            // each lane's sign bit alone (a .2d lane's 0 or 1 sits in its low word, which
            // UMAXV .4s still sees)
            self.a.ushr_v(k, 18, 18, k as u32 * 8 - 1);
            self.a.ushr_v(k, 19, 19, k as u32 * 8 - 1);
        }
        self.a.umaxv_s(18, 18);
        self.a.umaxv_s(19, 19);
        self.a.fmov_from_fp(false, X16, 18);
        self.a.fmov_from_fp(false, X17, 19);
        self.zc_flags(X16, Some(X17));
    }

    /// RFLAGS' arithmetic flags = ZF when `z` is zero (64 bits) and CF when `c` is, the others
    /// clear; the lazy flags marked materialized (instructions that write every arithmetic
    /// flag). Scratch T1, T2.
    fn zc_flags_body(&mut self, z: R, c: Option<R>) {
        self.a.ldr_uoff(8, T1, ST, off::RFLAGS);
        self.a.mov_imm(true, T2, fl::ARITH);
        self.a.bic(true, T1, T1, T2);
        self.a.cmp_imm(true, z, 0);
        self.a.cset(false, T2, Cond::Eq);
        self.a.orr_lsl(true, T1, T1, T2, 6);
        if let Some(c) = c {
            self.a.cmp_imm(true, c, 0);
            self.a.cset(false, T2, Cond::Eq);
            self.a.orr(true, T1, T1, T2);
        }
        self.a.str_uoff(8, T1, ST, off::RFLAGS);
        self.a.movz(true, FOP, MATERIALIZED as u32, 0);
        self.fop_stale = false;
        self.known = Some((MATERIALIZED, 0));
        self.nzcv = None;
    }

    /// [`Tr::zc_flags_body`] under cause flags (x86-emulator.md 10.46).
    fn zc_flags(&mut self, z: R, c: Option<R>) {
        let k = self.a.tag(cause::FLAGS);
        self.zc_flags_body(z, c);
        self.a.untag(k);
    }

    /// X17 = ZF (`zf`) or SF from lazy flags of a kind known only at run time.
    fn zs_dynamic_body(&mut self, zf: bool) {
        // (NZCV-CARRIER: the carrier's record form holds ZF and SF in its NZCV word)
        let nzcv = self.carrier.then(|| {
            self.a.cmp_imm(true, FOP, NZCV_OP as u32);
            let other = self.a.bcond_fwd(Cond::Ne);
            self.a.ubfx(false, X17, FS2, if zf { 30 } else { 31 }, 1);
            let done = self.a.bcond_fwd(Cond::Al);
            let here = self.a.pos();
            self.a.fix_bcond(other, here);
            done
        });
        self.a.tst_imm(false, FOP, 0xff);
        let rf = self.a.bcond_fwd(Cond::Eq);
        // the result shifted so that its size's top bit is bit 63
        self.a.lsr_imm(false, X17, FOP, 8);
        self.a.lsl_imm(false, X17, X17, 3);
        self.a.movz(false, X16, 64, 0);
        self.a.sub(false, X17, X16, X17);
        self.a.lslv(true, X16, FRES, X17);
        self.a.cmp_imm(true, X16, 0);
        self.a
            .cset(false, X17, if zf { Cond::Eq } else { Cond::Mi });
        let done = self.a.bcond_fwd(Cond::Al);
        let here = self.a.pos();
        self.a.fix_bcond(rf, here);
        self.a.ldr_uoff(8, X17, ST, off::RFLAGS);
        self.a.ubfx(false, X17, X17, if zf { 6 } else { 7 }, 1);
        let here = self.a.pos();
        self.a.fix_bcond(done, here);
        if let Some(p) = nzcv {
            self.a.fix_bcond(p, here);
        }
    }

    /// [`Tr::zs_dynamic_body`] under cause flags (x86-emulator.md 10.46).
    fn zs_dynamic(&mut self, zf: bool) {
        let k = self.a.tag(cause::FLAGS);
        self.zs_dynamic_body(zf);
        self.a.untag(k);
    }

    /// X17 = PF (1: the low byte of the result has even parity) from the lazy flags.
    fn pf_value_body(&mut self) {
        let dynamic = match self.known {
            Some((MATERIALIZED, _)) => {
                self.a.ldr_uoff(8, X17, ST, off::RFLAGS);
                self.a.ubfx(false, X17, X17, 2, 1);
                return;
            }
            Some(_) => false,
            None => true,
        };
        let mut rf = None;
        if dynamic {
            self.a.tst_imm(false, FOP, 0xff);
            rf = Some(self.a.bcond_fwd(Cond::Eq));
        }
        self.parity_of(FRES);
        if let Some(p) = rf {
            let done = self.a.bcond_fwd(Cond::Al);
            let here = self.a.pos();
            self.a.fix_bcond(p, here);
            self.a.ldr_uoff(8, X17, ST, off::RFLAGS);
            self.a.ubfx(false, X17, X17, 2, 1);
            let here = self.a.pos();
            self.a.fix_bcond(done, here);
        }
    }

    /// X17 = PF of the low byte of `r` (1: even parity). `r` is not X17.
    fn parity_of(&mut self, r: R) {
        self.a.and_imm(false, X17, r, 0xff);
        self.a.eor_lsr(false, X17, X17, X17, 4);
        self.a.eor_lsr(false, X17, X17, X17, 2);
        self.a.eor_lsr(false, X17, X17, X17, 1);
        self.a.and_imm(false, X17, X17, 1);
        self.a.eor_imm(false, X17, X17, 1);
    }

    /// [`Tr::pf_value_body`] under cause flags (x86-emulator.md 10.46).
    fn pf_value(&mut self) {
        let k = self.a.tag(cause::FLAGS);
        self.pf_value_body();
        self.a.untag(k);
    }

    fn cf_dynamic_body(&mut self) {
        let mut done = Vec::new();
        // materialized / INC / DEC: RFLAGS holds CF
        self.a.and_imm(false, X16, FOP, 0xff);
        self.a
            .mov_imm(false, X17, 1 << MATERIALIZED | 1 << INC | 1 << DEC);
        self.a.lsrv(false, X17, X17, X16);
        let not_rf = self.a.tbz_fwd(false, X17, 0);
        self.a.ldr_uoff(8, X17, ST, off::RFLAGS);
        self.a.and_imm(false, X17, X17, 1);
        done.push(self.a.bcond_fwd(Cond::Al));
        let here = self.a.pos();
        self.a.fix_tbz(not_rf, here);
        // ADD (r < a) and SUB (a < b) at any size (the operands are kept zero-extended)
        for (kind, cmp_res) in [(ADD, true), (SUB, false)] {
            self.a.cmp_imm(false, X16, kind as u32);
            let next = self.a.bcond_fwd(Cond::Ne);
            if cmp_res {
                self.a.cmp(true, FRES, FS1);
            } else {
                self.a.cmp(true, FS1, FS2);
            }
            self.a.cset(false, X17, Cond::Lo);
            done.push(self.a.bcond_fwd(Cond::Al));
            let here = self.a.pos();
            self.a.fix_bcond(next, here);
        }
        self.a.cmp_imm(false, X16, LOGIC as u32);
        let next = self.a.bcond_fwd(Cond::Ne);
        self.a.movz(false, X17, 0, 0);
        done.push(self.a.bcond_fwd(Cond::Al));
        let here = self.a.pos();
        self.a.fix_bcond(next, here);
        // ADC / SBB at 32 and 64 bits
        for (kind, size) in [(ADC, 4u8), (ADC, 8), (SBB, 4), (SBB, 8)] {
            self.a.cmp_imm(true, FOP, flag_op(kind, size) as u32);
            let next = self.a.bcond_fwd(Cond::Ne);
            self.cf_carry_chain(kind == ADC, size);
            done.push(self.a.bcond_fwd(Cond::Al));
            let here = self.a.pos();
            self.a.fix_bcond(next, here);
        }
        self.call_helper(super::HostSlot::Cond, 2);
        self.a.mov(true, X17, T0);
        let here = self.a.pos();
        for p in done {
            self.a.fix_bcond(p, here);
        }
    }

    /// [`Tr::cf_dynamic_body`] under cause flags (x86-emulator.md 10.46).
    fn cf_dynamic(&mut self) {
        let k = self.a.tag(cause::FLAGS);
        self.cf_dynamic_body();
        self.a.untag(k);
    }

    /// Condition base `b` when the producer is not known at translate time (flags set in an
    /// earlier block): set host NZCV from the lazy flags for the common producers (CMP/SUB and
    /// TEST/logic at 32/64 bits: `sub_map` then reads them like a native compare), else ask
    /// the interpreter's evaluator and encode its answer in NZCV.
    fn cond_dynamic_body(&mut self, b: u8, neg: bool) -> Cond {
        let mut done = Vec::new();
        // byte and word CMP/SUB and TEST too (BE after an 8-bit SUB from an
        // earlier block went to the helper)
        const KINDS: [(u64, u8); 8] = [
            (SUB, 8),
            (SUB, 4),
            (LOGIC, 8),
            (LOGIC, 4),
            (SUB, 1),
            (LOGIC, 1),
            (SUB, 2),
            (LOGIC, 2),
        ];
        // Config::flag_inline: INC/DEC/ADD too, for conditions that do not read CF (their
        // N/Z/V are a CMN/CMP's, their CF is not: a JLE after an INC from an earlier
        // block, 10.8 M helper calls a run in one game, ALGO 1-flags.md); 32-bit code first at its width,
        // without the 64-bit kinds it cannot produce
        const KINDS_32: [(u64, u8); 9] = [
            (SUB, 4),
            (LOGIC, 4),
            (INC, 4),
            (DEC, 4),
            (ADD, 4),
            (SUB, 1),
            (LOGIC, 1),
            (SUB, 2),
            (LOGIC, 2),
        ];
        const KINDS_64: [(u64, u8); 14] = [
            (SUB, 8),
            (SUB, 4),
            (LOGIC, 8),
            (LOGIC, 4),
            (INC, 4),
            (DEC, 4),
            (ADD, 4),
            (INC, 8),
            (DEC, 8),
            (ADD, 8),
            (SUB, 1),
            (LOGIC, 1),
            (SUB, 2),
            (LOGIC, 2),
        ];
        let kinds: &[(u64, u8)] = match (self.cfg.flag_inline, self.cfg.bits32) {
            (false, _) => &KINDS,
            (true, true) => &KINDS_32,
            (true, false) => &KINDS_64,
        };
        let uses_cf = matches!(b, 1 | 3);
        if self.carrier {
            // NZCV-CARRIER: the carrier's record form, every condition but parity
            self.a.cmp_imm(true, FOP, NZCV_OP as u32);
            let next = self.a.bcond_fwd(Cond::Ne);
            self.a.msr_nzcv(FS2);
            done.push(self.a.bcond_fwd(Cond::Al));
            let here = self.a.pos();
            self.a.fix_bcond(next, here);
        }
        for &(kind, size) in kinds {
            if uses_cf && matches!(kind, INC | DEC | ADD) {
                continue;
            }
            self.a.cmp_imm(true, FOP, flag_op(kind, size) as u32);
            let next = self.a.bcond_fwd(Cond::Ne);
            match kind {
                SUB | DEC => self.cmp_sized(FS1, FS2, size, false),
                INC | ADD => self.cmp_sized(FS1, FS2, size, true),
                _ => self.cmp_res0(size),
            }
            done.push(self.a.bcond_fwd(Cond::Al));
            let here = self.a.pos();
            self.a.fix_bcond(next, here);
        }
        self.call_helper(super::HostSlot::Cond, 2 * b as u64);
        // NZCV patterns that make sub_map(b) true / false
        const N: u64 = 1 << 31;
        const Z: u64 = 1 << 30;
        const C: u64 = 1 << 29;
        const V: u64 = 1 << 28;
        let (yes, no) = match b {
            0 => (V, 0),
            1 => (0, C),
            2 => (Z, 0),
            3 => (Z, C),
            4 => (N, 0),
            6 => (N, 0),
            _ => (Z, 0),
        };
        self.a.mov_imm(true, X16, yes);
        self.a.mov_imm(true, X17, no);
        self.a.cmp_imm(true, T0, 0);
        self.a.csel(true, X16, X16, X17, Cond::Ne);
        self.a.msr_nzcv(X16);
        let here = self.a.pos();
        for p in done {
            self.a.fix_bcond(p, here);
        }
        self.known = None;
        let c = sub_map(b).expect("b != 5");
        if neg { c.invert() } else { c }
    }

    /// [`Tr::cond_dynamic_body`] under cause flags (x86-emulator.md 10.46).
    fn cond_dynamic(&mut self, b: u8, neg: bool) -> Cond {
        let k = self.a.tag(cause::FLAGS);
        let r = self.cond_dynamic_body(b, neg);
        self.a.untag(k);
        r
    }

    /// Condition from the materialized RFLAGS word in the state.
    fn cond_from_rflags_body(&mut self, cc: u8) -> Cond {
        self.a.ldr_uoff(8, X16, ST, off::RFLAGS);
        let bit = |a: &mut Asm, n: u32| a.ubfx(true, X17, X16, n, 1);
        match cc >> 1 {
            0 => bit(&mut self.a, 11),
            1 => bit(&mut self.a, 0),
            2 => bit(&mut self.a, 6),
            3 => {
                self.a.ubfx(true, X17, X16, 6, 1);
                self.a.orr(true, X17, X17, X16);
                self.a.and_imm(true, X17, X17, 1);
            }
            4 => bit(&mut self.a, 7),
            5 => bit(&mut self.a, 2),
            6 => {
                self.a.eor_lsr(true, X17, X16, X16, 4);
                self.a.ubfx(true, X17, X17, 7, 1);
            }
            _ => {
                self.a.eor_lsr(true, X17, X16, X16, 4);
                self.a.orr_lsl(true, X17, X17, X16, 1);
                self.a.ubfx(true, X17, X17, 7, 1);
            }
        }
        self.a.cmp_imm(true, X17, 0);
        if cc & 1 != 0 { Cond::Eq } else { Cond::Ne }
    }

    /// [`Tr::cond_from_rflags_body`] under cause flags (x86-emulator.md 10.46).
    fn cond_from_rflags(&mut self, cc: u8) -> Cond {
        let k = self.a.tag(cause::FLAGS);
        let r = self.cond_from_rflags_body(cc);
        self.a.untag(k);
        r
    }

    /// DIV/IDIV r/m32/64: the common case natively (64-bit: RDX is the zero/sign extension of
    /// RAX; 32-bit: the quotient fits), everything else (#DE, 128/64-bit dividends) through the
    /// interpreter helper.
    fn div(&mut self, addr: u64, i: &Inst) {
        let s = i.size;
        let sf = s == 8;
        let signed = i.op == Op::Idiv;
        let d = i.ops[0];
        let narrow = self.cfg.int_fast && !sf;
        // (Config::int_fast: the 32-bit forms read the divisor in place; the MOV/SXT below
        // makes T1)
        let b = if narrow {
            self.read(&d, s, T1)
        } else {
            self.read_copy(&d, s, T1)
        };
        // Config::int_fast: the rare paths out of line ([`DivTail`]), unless the helper path's
        // canonicalization would have to run here (a pending flags record, unstored upper halves)
        // or a run counts its instructions' helper calls and fault exits (a deferred or screened
        // x87 run; Tr::finish's own replays)
        if self.cfg.int_fast
            && self.fin == 0
            && self.defer.is_none()
            && self.x87_scr.is_none()
            && self.f2.is_none()
            && !self.yc.has_dirty()
            && !self.yc.has_mm_dirty()
        {
            self.div_fast(addr, i, b);
            return;
        }
        if narrow && !signed {
            // Config::int_fast: DIV r/m32 with EDX zero (XOR EDX,EDX before it, the common
            // form) is a 32-bit UDIV; otherwise the 64-bit dividend as before
            self.a.mov(false, T1, b);
            let mut slow = vec![self.a.cbz_fwd(true, false, T1)];
            let wide = self.a.cbz_fwd(false, true, gp(2));
            self.a.udiv(false, T2, gp(0), T1);
            self.a.msub(false, X17, T2, T1, gp(0));
            let join = self.a.pos();
            self.a.mov(false, gp(0), T2);
            self.a.mov(false, gp(2), X17);
            let done = self.a.bcond_fwd(Cond::Al);
            let here = self.a.pos();
            self.a.fix_bcond(wide, here);
            self.a.mov(false, X16, gp(0));
            self.a.orr_lsl(true, X16, X16, gp(2), 32);
            self.a.udiv(true, T2, X16, T1);
            self.a.lsr_imm(true, X17, T2, 32);
            slow.push(self.a.cbz_fwd(true, true, X17));
            self.a.msub(true, X17, T2, T1, X16);
            let from = self.a.pos();
            self.a.b(from, join);
            let here = self.a.pos();
            for p in slow {
                self.a.fix_bcond(p, here);
            }
            self.helper_inst(addr, i);
            let here = self.a.pos();
            self.a.fix_bcond(done, here);
            self.known = None;
            return;
        }
        if !sf {
            if signed {
                self.a.sxt(T1, b, 4);
            } else {
                self.a.mov(false, T1, b);
            }
        }
        let mut slow = vec![self.a.cbz_fwd(true, false, T1)];
        if sf {
            if signed {
                self.a.asr_imm(true, X16, gp(0), 63);
                self.a.cmp(true, gp(2), X16);
                slow.push(self.a.bcond_fwd(Cond::Ne));
                // i64::MIN / -1 overflows (#DE)
                self.a.cmn_imm1(T1);
                let ok = self.a.bcond_fwd(Cond::Ne);
                self.a.mov_imm(true, X16, 1 << 63);
                self.a.cmp(true, gp(0), X16);
                slow.push(self.a.bcond_fwd(Cond::Eq));
                let here = self.a.pos();
                self.a.fix_bcond(ok, here);
                self.a.sdiv(true, T2, gp(0), T1);
            } else {
                let wide = self.a.cbz_fwd(true, true, gp(2));
                self.a.udiv(true, T2, gp(0), T1);
                self.a.msub(true, X17, T2, T1, gp(0));
                let narrow = self.a.bcond_fwd(Cond::Al);
                // RDX:RAX / src with RDX nonzero: #DE (the helper) unless RDX < src
                let here = self.a.pos();
                self.a.fix_bcond(wide, here);
                self.a.cmp(true, gp(2), T1);
                slow.push(self.a.bcond_fwd(Cond::Hs));
                self.udiv128();
                let here = self.a.pos();
                self.a.fix_bcond(narrow, here);
                self.a.mov(true, gp(0), T2);
                self.a.mov(true, gp(2), X17);
                let done = self.a.bcond_fwd(Cond::Al);
                let here = self.a.pos();
                for p in slow {
                    self.a.fix_bcond(p, here);
                }
                self.helper_inst(addr, i);
                let here = self.a.pos();
                self.a.fix_bcond(done, here);
                self.known = None;
                return;
            }
            self.a.msub(true, X17, T2, T1, gp(0));
        } else {
            // dividend EDX:EAX as a 64-bit value
            self.a.mov(false, X16, gp(0));
            self.a.orr_lsl(true, X16, X16, gp(2), 32);
            if signed {
                self.a.sdiv(true, T2, X16, T1);
                self.a.sxt(X17, T2, 4);
                self.a.cmp(true, X17, T2);
                slow.push(self.a.bcond_fwd(Cond::Ne));
            } else {
                self.a.udiv(true, T2, X16, T1);
                self.a.lsr_imm(true, X17, T2, 32);
                slow.push(self.a.cbz_fwd(true, true, X17));
            }
            self.a.msub(true, X17, T2, T1, X16);
        }
        self.a.mov(sf, gp(0), T2);
        self.a.mov(sf, gp(2), X17);
        let done = self.a.bcond_fwd(Cond::Al);
        let here = self.a.pos();
        for p in slow {
            self.a.fix_bcond(p, here);
        }
        self.helper_inst(addr, i);
        let here = self.a.pos();
        self.a.fix_bcond(done, here);
        self.known = None;
    }

    /// [`Tr::div`] under `Config::int_fast` with its rare paths out of line ([`DivTail`]): the
    /// common case is straight-line code with no taken branch. DIV r/m32 with EDX zero is a
    /// 32-bit UDIV, IDIV r/m32 with EDX the sign extension of EAX (CDQ) a 32-bit SDIV, DIV
    /// r/m64 with RDX zero a 64-bit UDIV, IDIV r/m64 with RDX the sign extension of RAX (CQO) a
    /// 64-bit SDIV; a zero divisor and INT_MIN / -1 take the helper (#DE), any other EDX/RDX
    /// the wide path. `b`: the divisor (r/m32: read in place; r/m64: in T1).
    fn div_fast(&mut self, addr: u64, i: &Inst, b: R) {
        let sf = i.size == 8;
        let signed = i.op == Op::Idiv;
        let start = self.a.pos();
        if !sf {
            if signed {
                self.a.sxt(T1, b, 4);
            } else {
                self.a.mov(false, T1, b);
            }
        }
        let mut slow = vec![self.a.cbz_fwd(true, false, T1)];
        let wide = if signed {
            // (CMP of the dividend with 1 sets V for INT_MIN alone; CCMN then sets Z for a
            // divisor of -1)
            self.a.cmp_asr(sf, gp(2), gp(0), if sf { 63 } else { 31 });
            let w = self.a.bcond_fwd(Cond::Ne);
            self.a.cmp_imm(sf, gp(0), 1);
            self.a.ccmn_imm(sf, T1, 1, 0, Cond::Vs);
            slow.push(self.a.bcond_fwd(Cond::Eq));
            self.a.sdiv(sf, T2, gp(0), T1);
            w
        } else {
            let w = self.a.cbz_fwd(sf, true, gp(2));
            self.a.udiv(sf, T2, gp(0), T1);
            w
        };
        self.a.msub(sf, X17, T2, T1, gp(0));
        let join = self.a.pos();
        self.a.mov(sf, gp(0), T2);
        self.a.mov(sf, gp(2), X17);
        if sf && signed {
            // (IDIV r/m64 with RDX other than CQO's: the 128-bit dividend in the helper)
            slow.push(wide);
        }
        // DIV/IDIV is not keeps_ycache: dirty halves were flushed before Tr::div, and self.yc is
        // forgotten immediately below, so div_tail runs with an empty live YCache mask.
        debug_assert!(!self.yc.has_dirty() && !self.yc.has_mm_dirty());
        self.div_tail.push(DivTail {
            addr,
            inst: *i,
            slow,
            wide: (!(sf && signed)).then_some((wide, join)),
            done: self.a.pos(),
            start,
        });
        // (what the helper call in the tail leaves, Tr::helper_inst_body)
        self.known = None;
        self.hi_zero = 0;
        self.yc.forget();
        self.nhelpers += 1;
    }

    /// The pending [`DivTail`]s, each mapped to its instruction ([`Tr::tail_bound`]); the code
    /// after them maps to what the code before them did.
    fn div_tails(&mut self) {
        if self.div_tail.is_empty() {
            return;
        }
        // (each tail was taken only where the site had no pending flags record, Tr::div; the
        // tails run as from their sites, so whatever finish left pending is set aside)
        let f2 = self.f2.take();
        let fop_stale = std::mem::take(&mut self.fop_stale);
        let ret = self.a.pos();
        // (the first tail's own bounds entry starts at `ret` too: the code after the tails maps
        // to the entries before them, not to that tail's instruction and its record)
        let before = self.bounds.len();
        for t in std::mem::take(&mut self.div_tail) {
            let from = self.a.pos();
            self.a.tag_class(cause::BODY, class_of(&t.inst));
            self.tail_bound(t.slow[0]);
            let mut slow = t.slow;
            if let Some((w, join)) = t.wide {
                let here = self.a.pos();
                self.a.fix_bcond(w, here);
                if t.inst.size == 8 {
                    // RDX:RAX / src with RDX nonzero: #DE (the helper) unless RDX < src
                    self.a.cmp(true, gp(2), T1);
                    slow.push(self.a.bcond_fwd(Cond::Hs));
                    self.udiv128();
                } else {
                    // the dividend EDX:EAX as a 64-bit value; a quotient that does not fit 32
                    // bits: #DE
                    self.a.mov(false, X16, gp(0));
                    self.a.orr_lsl(true, X16, X16, gp(2), 32);
                    if t.inst.op == Op::Idiv {
                        self.a.sdiv(true, T2, X16, T1);
                        self.a.sxt(X17, T2, 4);
                        self.a.cmp(true, X17, T2);
                        slow.push(self.a.bcond_fwd(Cond::Ne));
                    } else {
                        self.a.udiv(true, T2, X16, T1);
                        self.a.lsr_imm(true, X17, T2, 32);
                        slow.push(self.a.cbz_fwd(true, true, X17));
                    }
                    self.a.msub(true, X17, T2, T1, X16);
                }
                let at = self.a.pos();
                self.a.b(at, join);
            }
            let here = self.a.pos();
            for p in slow {
                self.a.fix_bcond(p, here);
            }
            self.helper_inst(t.addr, &t.inst);
            let at = self.a.pos();
            self.a.b(at, t.done);
            self.x87_spans.push((t.start, from, at + 4));
        }
        self.tail_bound_in(ret, before);
        self.f2 = f2;
        self.fop_stale = fop_stale;
        self.a.tag_class(cause::BODY, class::NONE);
    }

    /// RDX:RAX / T1 for RDX < T1 (the quotient fits 64 bits): T2 = the quotient, X17 = the
    /// remainder (one game's DIV r64: 7 K a run through the helper, x86-emulator.md 10.28).
    /// Long division by 32-bit digits of the normalized divisor (Knuth's algorithm D with two
    /// quotient digits, each estimated by one UDIV and corrected at most twice). Clobbers
    /// RAX, RDX (the caller writes both), T0, T1, AD, X16, x30 and d22 (v22: scratch of the
    /// legacy translator, no guest register lives there).
    fn udiv128(&mut self) {
        const LR: R = 30;
        let (u0, u1) = (gp(0), gp(2));
        // s = clz(v) (kept in d22); v <<= s; un32 = u1 << s | u0 >> (64 - s); un10 = u0 << s
        self.a.clz(true, X16, T1);
        self.a.fmov_to_fp(true, 22, X16);
        self.a.lslv(true, T1, T1, X16);
        self.a.lslv(true, T2, u1, X16);
        self.a.movz(false, AD, 64, 0);
        self.a.sub(false, AD, AD, X16);
        self.a.lsrv(true, X17, u0, AD);
        self.a.cmp_imm(false, X16, 0);
        self.a.csel(true, X17, ZR, X17, Cond::Eq);
        self.a.orr(true, T2, T2, X17);
        self.a.lslv(true, AD, u0, X16);
        // vn1 = v >> 32 (T0)
        self.a.lsr_imm(true, T0, T1, 32);
        // one quotient digit: q (X17) = un / vn1 corrected against the next dividend digit
        // `digit` (u0/u1 scratch); rhat in x30. un in `un` (T2).
        let digit = |t: &mut Self, low: bool| {
            t.a.udiv(true, X17, T2, T0);
            t.a.msub(true, LR, X17, T0, T2);
            let top = t.a.pos();
            t.a.lsr_imm(true, u0, X17, 32);
            let dec = t.a.cbz_fwd(true, true, u0);
            t.a.and_imm(true, u0, T1, 0xffff_ffff);
            t.a.mul(true, u0, X17, u0);
            if low {
                t.a.and_imm(true, u1, AD, 0xffff_ffff);
            } else {
                t.a.lsr_imm(true, u1, AD, 32);
            }
            t.a.orr_lsl(true, u1, u1, LR, 32);
            t.a.cmp(true, u0, u1);
            let ok = t.a.bcond_fwd(Cond::Ls);
            let here = t.a.pos();
            t.a.fix_bcond(dec, here);
            t.a.sub_imm(true, X17, X17, 1);
            t.a.add(true, LR, LR, T0);
            t.a.lsr_imm(true, u0, LR, 32);
            let back = t.a.cbz_fwd(true, false, u0);
            t.a.fix_bcond(back, top);
            let here = t.a.pos();
            t.a.fix_bcond(ok, here);
        };
        digit(self, false);
        // un21 = (un32 << 32 | un1) - q1 * v; q1 into x30's place... kept in u1's slot: X16
        self.a.lsr_imm(true, u1, AD, 32);
        self.a.orr_lsl(true, u1, u1, T2, 32);
        self.a.msub(true, T2, X17, T1, u1);
        self.a.mov(true, X16, X17);
        digit(self, true);
        // remainder = ((un21 << 32 | un0) - q0 * v) >> s; quotient = q1 << 32 | q0
        self.a.and_imm(true, u1, AD, 0xffff_ffff);
        self.a.orr_lsl(true, u1, u1, T2, 32);
        self.a.msub(true, u1, X17, T1, u1);
        self.a.orr_lsl(true, T2, X17, X16, 32);
        self.a.fmov_from_fp(true, AD, 22);
        self.a.lsrv(true, X17, u1, AD);
    }

    /// BT/BTS/BTR/BTC with a register or memory-with-immediate operand: CF = the bit (recorded
    /// as a 64-bit logical shift right by bit+1, whose CF is that bit), other flags are dead.
    fn bit_test(&mut self, addr: u64, i: &Inst, live: u64) {
        let s = i.size;
        let [d, src, _] = i.ops;
        let bits = 8 * s as u64;
        // ZF live (pwsh, Notepad++: the coverage baseline's Bt/8 and Bt/4): BT keeps
        // it, so the flags become materialized: RFLAGS with the old flags and the new CF.
        // SF/OF/AF/PF are undefined after BT; x86 hardware and Rosetta keep them, so when any
        // may be read (with ZF live or not: `cmp; bt; jl`) they are materialized too (a flags
        // helper, no instruction helper), else only ZF is computed (inline) and they are
        // cleared.
        // Config::fault_flags: a memory operand's read or store can fault, and the context then
        // shows the incoming flags, which the ZF-only path below has already cut down in
        // RFLAGS (where they live after INC/DEC or a materialization): materialized whole
        let others = live & (fl::SF | fl::OF | fl::AF | fl::PF) != 0
            || (self.cfg.fault_flags && live & fl::ZF != 0 && matches!(d, Operand::Mem(_)));
        let keep_zf = others || live & fl::ZF != 0;
        // (RFLAGS keeps its CF, which INC/DEC's lazy flags and materialized ones read, until
        // the new one replaces it below: the operand's read and store can fault first)
        if others {
            self.materialize_flags(4);
        } else if keep_zf {
            let c = self.cond(4);
            self.a.cset(false, T2, c);
            self.a.ldr_uoff(8, X16, ST, off::RFLAGS);
            self.a.mov_imm(true, X17, fl::ARITH & !fl::CF);
            self.a.bic(true, X16, X16, X17);
            self.a.orr_lsl(true, X16, X16, T2, 6);
            self.a.str_uoff(8, X16, ST, off::RFLAGS);
        }
        // LOCK BTS/BTR/BTC m (before: the interpreter helper): one LSE atomic on
        // the whole element, LDSETAL/LDCLRAL/LDEORAL with the bit's mask, so it faults exactly
        // where x86's locked read-modify-write of the element does (an element across a page
        // whose second page is read-only: a page fault, tests/split_lock_fault.rs). Under
        // FEAT_LSE2 an element inside one 16-byte granule is single-copy atomic whatever its
        // alignment; one that crosses a granule (a split lock) takes the helper, as Tr::atomic.
        // v = the old element, the bit's index in it c (imm) or T1
        if i.lock
            && let Operand::Mem(m) = d
        {
            let (b, o) = self.mem_addr(&m);
            let base = self.fold(b, o);
            let (at, c) = match src {
                Operand::Imm(c) => {
                    let c = c as u64 & (bits - 1);
                    self.a.mov_imm(true, X16, 1 << c);
                    (base, Some(c))
                }
                _ => {
                    // the element at EA + (sign-extended offset >> log2(bits)) * size (a 32-bit
                    // address wraps at 4 GiB, as x86's)
                    let r = self.read(&src, s, T1);
                    self.a.sxt(X17, r, s);
                    self.a.asr_imm(true, X17, X17, bits.trailing_zeros());
                    self.a
                        .add_lsl(!m.addr32, X17, base, X17, s.trailing_zeros());
                    assert!(self.a.and_imm(false, T1, r, bits - 1));
                    self.a.movz(true, X16, 1, 0);
                    self.a.lslv(true, X16, X16, T1);
                    (X17, None)
                }
            };
            // (Config::lock_faultsplit: no test; a split element's alignment fault takes the
            // helper, T2 the back-patch stub's scratch as it was the test's)
            let split = self.cfg.lock_inline && self.cfg.lock_faultsplit;
            let slow = (!split).then(|| {
                assert!(self.a.and_imm(true, T2, at, 15));
                self.a.cmp_imm(true, T2, 16 - s as u32);
                self.a.bcond_fwd(Cond::Hi)
            });
            let op = match i.op {
                Op::Bts => 3,
                Op::Btr => 1,
                _ => 2,
            };
            self.a.ldopal(s, op, X16, T0, at);
            self.bit_test_flags(live, keep_zf, T0, c);
            if let Some(slow) = slow {
                let done = self.a.bcond_fwd(Cond::Al);
                let here = self.a.pos();
                self.a.fix_bcond(slow, here);
                self.helper_inst(addr, i);
                let here = self.a.pos();
                self.a.fix_bcond(done, here);
            } else {
                self.split_tail(addr, i, if at == T2 { ZR } else { T2 });
            }
            self.known = None;
            self.nzcv = None;
            return;
        }
        // no flag read (live 0: no record, no ZF kept) of a register: BT does nothing, and
        // BTS/BTR/BTC of 32/64 bits shift by the index register as it is (LSLV of the width
        // masks it); the memory forms as before
        let reg = matches!(d, Operand::Gpr { .. });
        if reg && live == 0 && i.op == Op::Bt {
            self.known = None;
            return;
        }
        let v = match (d, src) {
            (Operand::Mem(m), Operand::Gpr { .. }) => {
                // BT m, r: the element at EA + (sign-extended offset >> log2(bits)) * size
                let (b, o) = self.mem_addr(&m);
                let base = self.fold(b, o);
                let r = self.read(&src, s, T1);
                self.a.sxt(X17, r, s);
                self.a
                    .asr_imm(true, X16, X17, (bits as u32).trailing_zeros());
                self.a.lsl_imm(true, X16, X16, (s as u32).trailing_zeros());
                self.a.add(true, X16, X16, base);
                self.a.ldr_uoff(s, T0, X16, 0);
                if i.op != Op::Bt {
                    // BTS/BTR/BTC m, r write the same element back (one program: 129 per run
                    // through the helper)
                    self.a.fmov_to_fp(true, VT, X16);
                }
                T0
            }
            // (BT writes no register: its element read where it is; BTS/BTR/BTC write the
            // destination before the flags read the old element, so they take a copy)
            _ if i.op == Op::Bt => self.read(&d, s, T0),
            _ => self.read_copy(&d, s, T0),
        };
        let imm = if let Operand::Imm(c) = src {
            Some(c as u64 & (bits - 1))
        } else {
            None
        };
        let raw = reg && live == 0 && s >= 4;
        let mut idx = T1;
        if imm.is_none() {
            // T1 = the bit's index in the element
            let r = self.read(&src, s, T1);
            if raw {
                idx = r;
            } else {
                let ok = self.a.and_imm(false, T1, r, bits - 1);
                debug_assert!(ok);
            }
        }
        // BTS/BTR/BTC store before the flags change: the flags at the store's fault are the
        // ones before the instruction (`v` and T1 are copies, so a register destination may
        // go first too; the store's address takes AD, x16 and x17 only)
        if i.op != Op::Bt {
            match imm {
                Some(c) => {
                    let m = 1u64 << c;
                    let ok = match i.op {
                        Op::Bts => self.a.orr_imm(true, T2, v, m),
                        Op::Btr => self.a.and_imm(true, T2, v, !m),
                        _ => self.a.eor_imm(true, T2, v, m),
                    };
                    debug_assert!(ok);
                }
                None => {
                    self.a.movz(true, X16, 1, 0);
                    self.a.lslv(!raw || s == 8, X16, X16, idx);
                    match i.op {
                        Op::Bts => self.a.orr(true, T2, v, X16),
                        Op::Btr => self.a.bic(true, T2, v, X16),
                        _ => self.a.eor(true, T2, v, X16),
                    }
                }
            }
            if let (Operand::Mem(_), Operand::Gpr { .. }) = (d, src) {
                self.a.fmov_from_fp(true, X16, VT);
                self.a.str_uoff(s, T2, X16, 0);
            } else {
                self.write(&d, s, T2);
            }
        }
        self.bit_test_flags(live, keep_zf, v, imm);
    }

    /// BT*'s flags from the old element (or byte) `v` and the bit's index in it (`imm`, else
    /// T1): CF the bit, ZF kept with `keep_zf` ([`Tr::bit_test`]).
    fn bit_test_flags(&mut self, live: u64, keep_zf: bool, v: R, imm: Option<u64>) {
        let live = if keep_zf { 0 } else { live };
        match imm {
            Some(c) => self.set_flags(live, SHR, 8, v, v, Src::I(c + 1)),
            None => {
                self.a.add_imm(true, X17, T1, 1);
                self.set_flags(live, SHR, 8, v, v, Src::R(X17));
            }
        }
        if keep_zf {
            match imm {
                Some(c) => self.a.ubfx(true, X16, v, c as u32, 1),
                None => {
                    self.a.lsrv(true, X16, v, T1);
                    let ok = self.a.and_imm(true, X16, X16, 1);
                    debug_assert!(ok);
                }
            }
            self.a.ldr_uoff(8, X17, ST, off::RFLAGS);
            self.a.bfi(true, X17, X16, 0, 1);
            self.a.str_uoff(8, X17, ST, off::RFLAGS);
            self.a.movz(true, FOP, MATERIALIZED as u32, 0);
            self.fop_stale = false;
            self.known = Some((MATERIALIZED, 0));
            self.nzcv = None;
        }
    }

    /// All lazy flags into the state's RFLAGS word (`site`: the caller, for the coverage
    /// profile); nothing to do when they are already materialized (pwsh's BT with ZF and
    /// other flags live: 30 K helper calls per run).
    /// Config::flag_inline: a 32/64-bit ADD/SUB/LOGIC/INC/DEC record known here is materialized
    /// inline; a record of a kind known only at run time goes through a switch over the three
    /// commonest ones at the code's width before the helper. Clobbers T1, X16, X17 and NZCV,
    /// as the helper call does.
    fn materialize_flags_body(&mut self, site: u64) {
        if self.cfg.flag_inline {
            self.f2_canon();
            self.fop_clear_if_dirty();
            self.nz_cur = None;
            self.nzcv = None;
            match self.known {
                Some((MATERIALIZED, _)) => return,
                Some((NZCV, _)) => return self.materialize_inline(NZCV, 8),
                Some((kind @ (ADD | SUB | LOGIC | INC | DEC), size @ (4 | 8))) => {
                    return self.materialize_inline(kind, size);
                }
                Some((SHR, size @ (4 | 8))) if self.cfg.save_cf_stub => {
                    return self.materialize_inline(SHR, size);
                }
                Some(_) => {}
                None => {
                    self.a.tst_imm(true, FOP, 0xff);
                    let mut done = vec![self.a.bcond_fwd(Cond::Eq)];
                    let mut kinds: Vec<(u64, u8)> = if self.cfg.bits32 {
                        vec![(SUB, 4), (LOGIC, 4), (ADD, 4)]
                    } else {
                        vec![(SUB, 4), (LOGIC, 4), (SUB, 8)]
                    };
                    if self.cfg.save_cf_stub {
                        // OPT-X64 Item 5: x264's 98k materialize site=1 SHR/4 calls
                        kinds.push((SHR, 4));
                        if !self.cfg.bits32 {
                            kinds.push((SHR, 8));
                        }
                    }
                    // (NZCV-CARRIER: the carrier's record form first, every block entry's)
                    let carrier = self.carrier.then_some((NZCV, 8));
                    for (kind, size) in carrier.into_iter().chain(kinds) {
                        self.a.cmp_imm(true, FOP, flag_op(kind, size) as u32);
                        let next = self.a.bcond_fwd(Cond::Ne);
                        self.materialize_inline(kind, size);
                        done.push(self.a.bcond_fwd(Cond::Al));
                        let here = self.a.pos();
                        self.a.fix_bcond(next, here);
                    }
                    self.call_helper(super::HostSlot::Materialize, site);
                    let here = self.a.pos();
                    for p in done {
                        self.a.fix_bcond(p, here);
                    }
                    return;
                }
            }
        }
        self.fop_clear_if_dirty();
        self.a.tst_imm(true, FOP, 0xff);
        let done = self.a.bcond_fwd(Cond::Eq);
        self.call_helper(super::HostSlot::Materialize, site);
        let here = self.a.pos();
        self.a.fix_bcond(done, here);
    }

    /// Every flag of the lazy record of `kind` (ADD, SUB, LOGIC, INC or DEC) at `size` (4 or 8)
    /// into the state's RFLAGS word, inline, as crate::flags `rflags` computes it (the
    /// helper's work): N/Z/C/V of the producer's own compare read back from NZCV, AF from
    /// a ^ b ^ r, PF from the result's low byte; INC/DEC keep the CF RFLAGS holds. NZCV
    /// (NZCV-CARRIER's record form): N/Z/C/V from FS2 as MRS left them, AF from FS1 ^ FRES. FOP
    /// is then MATERIALIZED. Clobbers T1, X16, X17 and NZCV.
    fn materialize_inline(&mut self, kind: u64, size: u8) {
        let sf = size == 8;
        let keep_cf = matches!(kind, INC | DEC);
        self.a.ldr_uoff(8, T1, ST, off::RFLAGS);
        self.a.mov_imm(
            true,
            X17,
            if keep_cf {
                fl::ARITH & !fl::CF
            } else {
                fl::ARITH
            },
        );
        self.a.bic(true, T1, T1, X17);
        match kind {
            NZCV => self.a.mov(true, X16, FS2),
            LOGIC | SHR => self.a.cmp_imm(sf, FRES, 0),
            SUB | DEC => self.a.cmp(sf, FS1, FS2),
            _ => self.a.cmn(sf, FS1, FS2),
        }
        if kind != NZCV {
            self.a.mrs_nzcv(X16);
        }
        // Z and N (bits 30 and 31) are ZF and SF (bits 6 and 7)
        self.a.lsr_imm(true, X17, X16, 30);
        self.a.bfi(true, T1, X17, 6, 2);
        if kind == SHR {
            // OF = MSB of original operand (FS1 & sign_bit(size)); AF = 0 (already cleared)
            self.a.lsr_imm(sf, X17, FS1, 8 * size as u32 - 1);
            self.a.bfi(true, T1, X17, 11, 1);
            // CF = FS2 <= bits && ((FS1 >> (FS2 - 1)) & 1 != 0)
            self.a.sub_imm(true, X17, FS2, 1);
            self.a.lsrv(true, X17, FS1, X17);
            let ok = self.a.and_imm(false, X17, X17, 1);
            debug_assert!(ok);
            self.a.cmp_imm(true, FS2, 8 * size as u32);
            self.a.csel(true, X17, X17, ZR, Cond::Ls);
            self.a.orr(true, T1, T1, X17);
        } else if kind != LOGIC {
            // V (bit 28): OF
            self.a.lsr_imm(true, X17, X16, 28);
            self.a.bfi(true, T1, X17, 11, 1);
            if !keep_cf {
                // C (bit 29): ADD's carry, SUB's inverted borrow
                self.a.ubfx(true, X17, X16, 29, 1);
                if matches!(kind, SUB | NZCV) {
                    let ok = self.a.eor_imm(false, X17, X17, 1);
                    debug_assert!(ok);
                }
                self.a.orr(true, T1, T1, X17);
            }
            if kind == NZCV {
                self.a.eor(true, X17, FS1, FRES);
            } else {
                self.a.eor(true, X17, FS1, FS2);
                self.a.eor(true, X17, X17, FRES);
            }
            self.a.lsr_imm(true, X17, X17, 4);
            self.a.bfi(true, T1, X17, 4, 1);
        }
        self.parity_of(FRES);
        self.a.orr_lsl(true, T1, T1, X17, 2);
        self.a.str_uoff(8, T1, ST, off::RFLAGS);
        self.a.movz(true, FOP, MATERIALIZED as u32, 0);
        self.fop_stale = false;
    }

    /// [`Tr::materialize_flags_body`] under cause flags (x86-emulator.md 10.46).
    fn materialize_flags(&mut self, site: u64) {
        let k = self.a.tag(cause::FLAGS);
        self.materialize_flags_body(site);
        self.a.untag(k);
    }

    /// RCL / RCR of a 32-bit operand by an immediate or CL (crate::interp::shift): the 33-bit
    /// value CF:operand rotated by the count masked to 5 bits (zero: nothing changes but a
    /// 32-bit register's zero extension), CF = the bit rotated into it, OF = the result's top
    /// bit XOR CF (RCL) or its two top bits XORed (RCR), as the interpreter (x86 defines OF
    /// for a count of one only). Other live flags are materialized first: only CF and OF
    /// change.
    fn rotate_cf(&mut self, i: &Inst, live: u64) {
        let [d, src, _] = i.ops;
        let rcl = i.op == Op::Rcl;
        let flags = live & (fl::CF | fl::OF) != 0;
        let imm = match src {
            Operand::Imm(c) => {
                let c = (c as u64 as u32) & 31;
                if c == 0 {
                    // nothing changes but a 32-bit register's zero extension
                    if let Operand::Gpr { num, .. } = d {
                        self.a.mov(false, gp(num), gp(num));
                    }
                    return;
                }
                Some(c)
            }
            _ => None,
        };
        if flags && live & !(fl::CF | fl::OF) != 0 {
            // (the helper this may call clobbers NZCV: CF from the materialized word)
            self.materialize_flags(7);
            self.a.ldr_uoff(8, X17, ST, off::RFLAGS);
            self.a.and_imm(false, T2, X17, 1);
        } else {
            // CF first (it may ask the evaluator, which clobbers T0/T1)
            let c = self.cond(2);
            self.a.cset(false, T2, c);
        }
        let a = self.read_copy(&d, 4, T0);
        let mut skip = None;
        if imm.is_none() {
            self.a.and_imm(false, AD, gp(1), 31);
            skip = Some(self.a.cbz_fwd(false, false, AD));
        }
        // T1 = CF:operand (33 bits), X16 = it rotated within 33 bits
        self.a.orr_lsl(true, T1, a, T2, 32);
        match (imm, rcl) {
            (Some(k), false) => {
                self.a.lsr_imm(true, X16, T1, k);
                self.a.lsl_imm(true, X17, T1, 33 - k);
            }
            (Some(k), true) => {
                self.a.lsl_imm(true, X16, T1, k);
                self.a.lsr_imm(true, X17, T1, 33 - k);
            }
            (None, false) => {
                self.a.lsrv(true, X16, T1, AD);
                self.a.movz(false, X17, 33, 0);
                self.a.sub(false, X17, X17, AD);
                self.a.lslv(true, X17, T1, X17);
            }
            (None, true) => {
                self.a.lslv(true, X16, T1, AD);
                self.a.movz(false, X17, 33, 0);
                self.a.sub(false, X17, X17, AD);
                self.a.lsrv(true, X17, T1, X17);
            }
        }
        self.a.orr(true, X16, X16, X17);
        // T2 = the result (32 bits), T1 = CF | OF << 11
        self.a.mov(false, T2, X16);
        self.a.ubfx(true, T1, X16, 32, 1);
        self.a.lsr_imm(false, X17, T2, 31);
        if rcl {
            self.a.eor(false, X17, X17, T1);
        } else {
            self.a.eor_lsr(false, X17, X17, T2, 30);
            self.a.and_imm(false, X17, X17, 1);
        }
        self.a.orr_lsl(false, T1, T1, X17, 11);
        self.write(&d, 4, T2);
        if flags {
            self.a.ldr_uoff(8, X17, ST, off::RFLAGS);
            self.a.mov_imm(true, AD, fl::CF | fl::OF);
            self.a.bic(true, X17, X17, AD);
            self.a.orr(true, X17, X17, T1);
            self.a.str_uoff(8, X17, ST, off::RFLAGS);
            self.a.movz(true, FOP, MATERIALIZED as u32, 0);
        }
        if let Some(p) = skip {
            if matches!(d, Operand::Gpr { .. }) {
                // a zero count still zero-extends a 32-bit register
                let done = self.a.bcond_fwd(Cond::Al);
                let here = self.a.pos();
                self.a.fix_bcond(p, here);
                self.write(&d, 4, a);
                let here = self.a.pos();
                self.a.fix_bcond(done, here);
            } else {
                let here = self.a.pos();
                self.a.fix_bcond(p, here);
            }
            self.known = None;
        } else if flags {
            self.known = Some((MATERIALIZED, 0));
            self.fop_stale = false;
        }
        self.nzcv = None;
    }

    /// Config::flags_nzcv: LAHF/SAHF/PUSHF/POPF through the carrier in this translation.
    fn flags_nzcv_on(&self) -> bool {
        self.cfg.flags_nzcv && self.carrier && !self.cfg.interp_only
    }

    /// Config::flags_nzcv: `rd` = CF, PF, AF, ZF, SF (and OF with `of`) at their RFLAGS bits,
    /// the rest clear, from the carrier's record form (FS2 = NZCV as MRS returns it, C = NOT CF;
    /// PF = even parity of FRES's low byte; AF = bit 4 of FS1 ^ FRES). Scratch X16, T2.
    fn flags_from_carrier(&mut self, rd: R, of: bool) {
        // N, Z, C, V to bits 7, 6, 5, 4
        self.a.lsr_imm(false, X16, FS2, 24);
        self.a.and_imm(false, rd, X16, 0xc0);
        self.a.ubfx(false, T2, X16, 5, 1);
        self.a.eor_imm(false, T2, T2, 1);
        self.a.orr(false, rd, rd, T2);
        if of {
            self.a.ubfx(false, T2, X16, 4, 1);
            self.a.orr_lsl(false, rd, rd, T2, 11);
        }
        self.a.eor(false, T2, FS1, FRES);
        self.a.and_imm(false, T2, T2, 0x10);
        self.a.orr(false, rd, rd, T2);
        self.a.eor_lsr(false, T2, FRES, FRES, 4);
        self.a.eor_lsr(false, T2, T2, T2, 2);
        self.a.eor_lsr(false, T2, T2, T2, 1);
        self.a.and_imm(false, T2, T2, 1);
        self.a.eor_imm(false, T2, T2, 1);
        self.a.orr_lsl(false, rd, rd, T2, 2);
    }

    /// Config::flags_nzcv: the flags in `v` (SF, ZF, AF, PF, CF at their RFLAGS bits) as a
    /// record of kind NZCV and in host NZCV; V from bit
    /// `of.1` of `of.0`, else clear (OF dead). Scratch T2; `v` and `of.0` are read before
    /// FS2, FRES and FS1 are written, so neither may be one of them.
    fn nzcv_record(&mut self, v: R, of: Option<(R, u32)>) {
        self.a.ubfx(false, T2, v, 0, 1);
        self.a.eor_imm(false, T2, T2, 1);
        if let Some((r, bit)) = of {
            self.a.ubfx(false, X16, r, bit, 1);
        }
        self.a.and_imm(false, FS2, v, 0xc0);
        self.a.lsl_imm(false, FS2, FS2, 24);
        self.a.orr_lsl(false, FS2, FS2, T2, 29);
        if of.is_some() {
            self.a.orr_lsl(false, FS2, FS2, X16, 28);
        }
        self.a.ubfx(false, FRES, v, 2, 1);
        self.a.eor_imm(false, FRES, FRES, 1);
        self.a.and_imm(false, FS1, v, 0x10);
        self.a.eor(false, FS1, FS1, FRES);
        self.a.movz(true, FOP, NZCV_OP as u32, 0);
        self.fop_stale = false;
        self.a.msr_nzcv(FS2);
        self.known = Some((NZCV, 8));
        self.f2 = None;
        self.nzcv = Some(NZCV);
        self.carried = false;
        self.nzcv_live_from = Some(self.a.code.len());
    }

    /// LAHF: AH = SF:ZF:0:AF:0:PF:1:CF, computed inline from the lazy flags whatever their
    /// producer (its kind is in FOP at run time; only CF of the rare kinds asks the
    /// evaluator, as `cf_dynamic`). The flags stay as they are. Scratch X16, X17, AD, T2.
    fn lahf(&mut self) {
        if matches!(self.known, Some((MATERIALIZED, _))) {
            self.a.ldr_uoff(8, X17, ST, off::RFLAGS);
            // (0xd5 is no logical immediate)
            self.a.movz(false, T2, 0xd5, 0);
            self.a.and(false, T2, X17, T2);
        } else {
            let known = self.known.take();
            // CF first: its rare kinds call the evaluator, which may clobber T2
            self.cf_dynamic();
            self.a.mov(false, T2, X17);
            self.pf_value();
            self.a.orr_lsl(false, T2, T2, X17, 2);
            self.af_dynamic();
            self.a.orr_lsl(false, T2, T2, X17, 4);
            self.zs_dynamic(true);
            self.a.orr_lsl(false, T2, T2, X17, 6);
            self.zs_dynamic(false);
            self.a.orr_lsl(false, T2, T2, X17, 7);
            self.known = known;
        }
        self.a.orr_imm(false, T2, T2, 2);
        self.a.bfi(true, gp(0), T2, 8, 8);
        self.nzcv = None;
        self.nzcv_live_from = None;
    }

    /// X17 = AF from the lazy flags of a kind known only at run time (crate::flags::af: bit 4
    /// of a ^ b ^ r after ADD/SUB/ADC/SBB/INC/DEC, clear after the others, RFLAGS's when
    /// materialized). Scratch X16.
    fn af_dynamic_body(&mut self) {
        self.a.tst_imm(false, FOP, 0xff);
        let rf = self.a.bcond_fwd(Cond::Eq);
        self.a.and_imm(false, X16, FOP, 0xff);
        // (NZCV-CARRIER: the carrier's record form too, its src2 bit 4 clear: AF = bit 4 of
        // src1 ^ res)
        let nzcv = if self.carrier { 1 << NZCV } else { 0 };
        self.a.mov_imm(
            false,
            X17,
            1 << ADD | 1 << SUB | 1 << ADC | 1 << SBB | 1 << INC | 1 << DEC | nzcv,
        );
        self.a.lsrv(false, X17, X17, X16);
        self.a.and_imm(false, X16, X17, 1);
        self.a.eor(true, X17, FS1, FS2);
        self.a.eor(true, X17, X17, FRES);
        self.a.ubfx(false, X17, X17, 4, 1);
        self.a.and(false, X17, X17, X16);
        let done = self.a.bcond_fwd(Cond::Al);
        let here = self.a.pos();
        self.a.fix_bcond(rf, here);
        self.a.ldr_uoff(8, X17, ST, off::RFLAGS);
        self.a.ubfx(false, X17, X17, 4, 1);
        let here = self.a.pos();
        self.a.fix_bcond(done, here);
    }

    /// [`Tr::af_dynamic_body`] under cause flags (x86-emulator.md 10.46).
    fn af_dynamic(&mut self) {
        let k = self.a.tag(cause::FLAGS);
        self.af_dynamic_body();
        self.a.untag(k);
    }

    /// XLAT: AL = the byte at (E)BX + AL (zero-extended; 32-bit addressing wraps at 4 GB),
    /// with the segment override's base, under the configured memory ordering.
    fn xlat(&mut self, addr: u64, i: &Inst) {
        let Operand::Mem(m) = i.ops[0] else {
            self.helper_inst(addr, i);
            return;
        };
        self.a.uxt(X16, gp(0), 1);
        self.a.add(!m.addr32, AD, gp(3), X16);
        match m.seg {
            Seg::None => {}
            Seg::Fs | Seg::Gs => {
                let o = if m.seg == Seg::Fs {
                    off::FS_BASE
                } else {
                    off::GS_BASE
                };
                self.a.ldr_uoff(8, X17, ST, o);
                self.a.add(true, AD, AD, X17);
            }
        }
        match self.tso_for(&m) {
            Tso::None | Tso::Hardware => self.a.ldur(1, X16, AD, 0),
            Tso::Rcpc => self.a.ldapur(1, X16, AD, 0),
            Tso::AcqRel => self.a.ldar(1, X16, AD),
            Tso::Fence => {
                self.a.ldur(1, X16, AD, 0);
                self.a.dmb_ishld();
            }
        }
        self.a.bfi(true, gp(0), X16, 0, 8);
    }

    /// Store the current CF into the state's RFLAGS word (INC/DEC preserve it).
    fn save_cf_body(&mut self) {
        // (Config::rmw_pend: the current kind, when the translation knows it)
        let cur = self.f2.map(|p| p.kind).or(self.known.map(|k| k.0));
        if self.cfg.rmw_pend && matches!(cur, Some(MATERIALIZED | INC | DEC)) {
            return; // RFLAGS holds CF already
        }
        if self.known.is_none()
            && self.nz_cur.is_none()
            && !(self.cfg.rmw_pend && self.f2.is_some())
        {
            // Unknown producer (block entry): when it was INC/DEC or flags are materialized,
            // RFLAGS already holds CF. That is every iteration of a `dec reg; jnz` loop, which
            // otherwise paid a helper call per iteration (~6 ns).
            // (the producer's kind is in the FOP register; the state copy is stale here)
            self.a.and_imm(false, X16, FOP, 0xff);
            self.a
                .mov_imm(false, X17, 1 << MATERIALIZED | 1 << INC | 1 << DEC);
            self.a.lsrv(false, X17, X17, X16);
            let skip = self.a.tbz_fwd(true, X17, 0);
            if self.cfg.save_cf_stub {
                // OPT-X64 Item 5: keep the 4-word fast-path skip inline for hot
                // `dec r; jcc` loops (0 BL overhead on iterations 2..N) and call the shared
                // register-only stub (1 BL, 5 words total vs ~189 inline) for all other kinds.
                self.bl_to(self.stubs.save_cf);
                let to = self.a.pos();
                self.a.fix_tbz(skip, to);
                return;
            }
            // CF of the common producers inline: CMP/SUB (a < b), ADD (res < a), logic (0)
            let mut store = Vec::new();
            if self.carrier {
                // (NZCV-CARRIER: the carrier's record form, CF = NOT C)
                self.a.cmp_imm(true, FOP, NZCV_OP as u32);
                let next = self.a.bcond_fwd(Cond::Ne);
                self.a.ubfx(true, T2, FS2, 29, 1);
                let ok = self.a.eor_imm(true, T2, T2, 1);
                debug_assert!(ok);
                store.push(self.a.bcond_fwd(Cond::Al));
                let here = self.a.pos();
                self.a.fix_bcond(next, here);
            }
            // (byte and word forms too: the coverage baseline's top flag helper)
            for (kind, size) in [
                (SUB, 4u8),
                (SUB, 8),
                (ADD, 4),
                (ADD, 8),
                (LOGIC, 4),
                (LOGIC, 8),
                (SUB, 1),
                (ADD, 1),
                (LOGIC, 1),
                (SUB, 2),
                (ADD, 2),
                (LOGIC, 2),
            ] {
                self.a.cmp_imm(true, FOP, flag_op(kind, size) as u32);
                let next = self.a.bcond_fwd(Cond::Ne);
                match kind {
                    SUB => {
                        self.cmp_sized(FS1, FS2, size, false);
                        self.a.cset(false, T2, Cond::Lo);
                    }
                    ADD => {
                        self.cmp_sized(FRES, FS1, size, false);
                        self.a.cset(false, T2, Cond::Lo);
                    }
                    _ => self.a.movz(false, T2, 0, 0),
                }
                store.push(self.a.bcond_fwd(Cond::Al));
                let here = self.a.pos();
                self.a.fix_bcond(next, here);
            }
            // Config::flag_inline: shifts and ADC/SBB at the code's widths and SBB r8 too, with
            // cf_value's code (one game: INC/DEC and SBB r8 after a producer of an earlier block,
            // 5.2 M helper calls a run, ALGO 1-flags.md)
            if self.cfg.flag_inline {
                let sizes: &[u8] = if self.cfg.bits32 { &[4] } else { &[8, 4] };
                let mut kinds: Vec<(u64, u8)> = sizes
                    .iter()
                    .flat_map(|&s| [SHL, SHR, SAR, ADC, SBB].map(|k| (k, s)))
                    .collect();
                kinds.push((SBB, 1));
                for (kind, size) in kinds {
                    self.a.cmp_imm(true, FOP, flag_op(kind, size) as u32);
                    let next = self.a.bcond_fwd(Cond::Ne);
                    self.cf_of_kind(kind, size);
                    self.a.mov(true, T2, X17);
                    store.push(self.a.bcond_fwd(Cond::Al));
                    let here = self.a.pos();
                    self.a.fix_bcond(next, here);
                }
            }
            self.call_helper(super::HostSlot::SaveCf, 0);
            let done = self.a.bcond_fwd(Cond::Al);
            let here = self.a.pos();
            for p in store {
                self.a.fix_bcond(p, here);
            }
            self.a.ldr_uoff(8, X17, ST, off::RFLAGS);
            self.a.bfi(true, X17, T2, 0, 1);
            self.a.str_uoff(8, X17, ST, off::RFLAGS);
            let to = self.a.pos();
            self.a.fix_tbz(skip, to);
            self.a.fix_bcond(done, to);
            return;
        }
        // (the whole word, as every RFLAGS writer: a one-byte store here stalled the carrier's
        // 64-bit reloads of it a few words later, which cannot forward from a narrower store;
        // 17 ns a call on TGAP's _var_inc_call rows)
        let c = self.cond(2);
        self.a.cset(true, T2, c);
        self.a.ldr_uoff(8, X17, ST, off::RFLAGS);
        self.a.bfi(true, X17, T2, 0, 1);
        self.a.str_uoff(8, X17, ST, off::RFLAGS);
    }

    /// Config::fault_flags: on a block-ending Jcc's fall-through exit, the flag record its
    /// producer left out (`exit_rec`, planned in translate_tagged): the operands taken again
    /// from the registers (INC/DEC: the result less or more one; SUB of an immediate: the result
    /// plus it, wrapping at the width; CMP/TEST: unchanged), and
    /// INC/DEC's CF saved from the record before it, as the producer itself would have done.
    fn exit_record(&mut self) {
        let Some((i, known, live)) = self.exit_rec.take() else {
            return;
        };
        let k = self.a.tag(cause::FLAGS);
        self.nzcv = None;
        self.nz_cur = None;
        self.known = known;
        self.nzcv_live_from = None;
        let (s, sf) = (i.size, i.size == 8);
        let [d, src, _] = i.ops;
        match i.op {
            Op::Inc | Op::Dec => {
                if live & fl::CF != 0 {
                    self.save_cf();
                }
                let r = self.read(&d, s, T0);
                let inc = i.op == Op::Inc;
                if inc {
                    self.a.sub_imm(sf, T1, r, 1);
                } else {
                    self.a.add_imm(sf, T1, r, 1);
                }
                self.set_flags(live, if inc { INC } else { DEC }, s, r, T1, Src::I(1));
            }
            Op::Sub => {
                let Operand::Imm(v) = src else {
                    unreachable!("exit_record_form: SUB of an immediate")
                };
                let v = v as u64 & mask(s);
                let r = self.read(&d, s, T0);
                if v < 4096 {
                    self.a.add_imm(sf, T1, r, v as u32);
                } else {
                    self.a.mov_imm(true, T1, v);
                    self.a.add(sf, T1, r, T1);
                }
                self.set_flags(live, SUB, s, r, T1, Src::I(v));
            }
            _ => {
                let a = self.read(&d, s, T0);
                let b = match src {
                    Operand::Imm(v) => {
                        let v = v as u64 & mask(s);
                        self.a.mov_imm(true, T1, v);
                        Src::I(v)
                    }
                    _ => Src::R(self.read(&src, s, T1)),
                };
                let bv = match b {
                    Src::R(r) => r,
                    Src::I(_) => T1,
                };
                let kind = if i.op == Op::Cmp {
                    self.a.sub(sf, T2, a, bv);
                    SUB
                } else {
                    self.a.and(sf, T2, a, bv);
                    LOGIC
                };
                self.set_flags(live, kind, s, T2, a, b);
            }
        }
        self.a.untag(k);
    }

    /// [`Tr::save_cf_body`] under cause flags (x86-emulator.md 10.46).
    fn save_cf(&mut self) {
        let k = self.a.tag(cause::FLAGS);
        self.save_cf_body();
        self.a.untag(k);
    }

    /// NZCV-CARRIER: ADC / SBB (not LOCK of memory) with the carry-in in host C: ADC and ADCS
    /// add C, SBC and SBCS subtract NOT C. After an ADD-form host op C is CF, after a SUB-form
    /// one (and the carrier's record form) NOT CF: one CFINV where the polarity is the other
    /// one; a carry known only as a condition goes into C by a compare. At 32/64 bits with
    /// live flags ADCS / SBCS leave the instruction's flags in NZCV for the next one (nz_map's
    /// ADD / SUB forms: C = CF after ADCS, NOT CF after SBCS), and their record only when it
    /// is not elided ([`nzcv_kind`]). 8/16 bits take the carry the same way and keep the
    /// record. A memory destination is stored before the record, as the record contract's
    /// arm does (the flags at a faulting store are the ones before the instruction).
    fn adc_sbb_nzcv(&mut self, i: &Inst, live: u64) {
        let s = i.size;
        let sf = s == 8;
        let [d, src, _] = i.ops;
        let adc = i.op == Op::Adc;
        let mem = matches!(d, Operand::Mem(_));
        let k = self.a.tag(cause::FLAGS);
        match self.cond_body(2) {
            Cond::Hs if adc => {}
            Cond::Lo if !adc => {}
            Cond::Hs | Cond::Lo => self.a.cfinv(),
            c => {
                self.a.cset(false, T2, c);
                if adc {
                    self.a.cmp_imm(false, T2, 1);
                } else {
                    self.a.cmp(false, ZR, T2);
                }
            }
        }
        self.a.untag(k);
        let a = self.read(&d, s, T0);
        let (b, bs) = match src {
            Operand::Imm(v) if v as u64 & mask(s) == 0 => (ZR, Src::I(0)),
            _ => {
                let b = self.read(&src, s, T1);
                (b, Src::R(b))
            }
        };
        let nz = live != 0 && s >= 4;
        let record = live != 0 && !self.elide;
        let rd = match Self::dst_reg(&d) {
            Some(r) if !record => r,
            _ => X16,
        };
        match (adc, nz) {
            (true, true) => self.a.adcs(sf, rd, a, b),
            (true, false) => self.a.adc(sf, rd, a, b),
            (false, true) => self.a.sbcs(sf, rd, a, b),
            (false, false) => self.a.sbc(sf, rd, a, b),
        }
        if mem {
            self.write_rmw(&d, s, X16);
        }
        self.set_flags(live, if adc { ADC } else { SBB }, s, X16, a, bs);
        if !mem && rd == X16 {
            self.write_rmw(&d, s, X16);
        }
        if nz {
            self.nzcv = Some(if adc { ADD } else { SUB });
        }
    }

    /// Locked read-modify-writes of memory (and CMPXCHG / XADD / XCHG with a memory operand,
    /// locked or not) as LSE atomics with acquire + release: CASAL, LD<op>AL, SWPAL. Wine's
    /// i386 SRW locks and critical sections run LOCK CMPXCHG, which went through the
    /// interpreter (3.4 M/s in one game). A misaligned operand (x86 allows split locks,
    /// LSE faults on them) takes the interpreter. False: not handled here.
    fn atomic(&mut self, addr: u64, i: &Inst, live: u64) -> bool {
        let s = i.size;
        let [d, src, _] = i.ops;
        let (m, reg) = match (d, src) {
            (Operand::Mem(m), r) => (m, r),
            (r, Operand::Mem(m)) if i.op == Op::Xchg => (m, r),
            _ => return false,
        };
        // (LSE op, flag kind, operand transform: 0 none, 1 negate, 2 invert)
        let alu = match i.op {
            Op::Add => Some((0, ADD, 0)),
            Op::Sub => Some((0, SUB, 1)),
            Op::And => Some((1, LOGIC, 2)),
            Op::Or => Some((3, LOGIC, 0)),
            Op::Xor => Some((2, LOGIC, 0)),
            Op::Inc => Some((0, INC, 0)),
            Op::Dec => Some((0, DEC, 1)),
            Op::Cmpxchg | Op::Xadd | Op::Xchg => None,
            Op::Neg | Op::Not if self.cfg.lock_inline => None,
            _ => return false,
        };
        if matches!(i.op, Op::Inc | Op::Dec) && live & fl::CF != 0 {
            self.save_cf();
        }
        // operand values first (they may live in registers the address needs)
        let b = match i.op {
            Op::Inc | Op::Dec => {
                self.a.movz(true, T1, 1, 0);
                T1
            }
            Op::Not => {
                self.a.movn(true, T1, 0, 0);
                T1
            }
            Op::Neg => T1,
            Op::Cmpxchg => {
                let acc = Operand::Gpr { num: 0, size: s };
                self.read_copy(&acc, s, T0);
                self.read(&reg, s, T1)
            }
            _ => self.read_copy(&reg, s, T1),
        };
        let (base, off) = self.mem_addr(&m);
        let a = self.fold(base, off);
        // FEAT_LSE2 (a JIT requirement, check_lse2): an LSE atomic on an operand inside one
        // aligned 16-byte granule is single-copy atomic and does not fault whatever its
        // alignment; only an operand that crosses a granule (a split lock) takes the helper.
        // Config::lock_faultsplit: through the atomic's alignment fault, with no test here
        // (LOCK NEG keeps it: its plain read comes first); X17 the back-patch stub's scratch,
        // as it was the test's
        let split = s != 1 && self.cfg.lock_inline && self.cfg.lock_faultsplit && i.op != Op::Neg;
        let slow = match s {
            1 => None,
            _ if split => None,
            _ if self.cfg.lock_inline => {
                assert!(self.a.and_imm(true, X17, a, 15));
                self.a.cmp_imm(true, X17, 16 - s as u32);
                Some(self.a.bcond_fwd(Cond::Hi))
            }
            _ => {
                self.a.tst_imm(true, a, s as u64 - 1);
                Some(self.a.bcond_fwd(Cond::Ne))
            }
        };
        match (i.op, alu) {
            (Op::Cmpxchg, _) => {
                // T0 = the accumulator, X16 = expected -> the old value
                self.a.mov(true, X16, T0);
                self.a.casal(s, X16, b, a);
                if live != 0 {
                    self.a.sub(true, T2, T0, X16);
                    self.set_flags(live, SUB, s, T2, T0, Src::R(X16));
                }
                // the accumulator gets the old value on a mismatch (a 32-bit one is then
                // zero-extended; on a match it is left alone)
                match s {
                    8 => self.a.mov(true, gp(0), X16),
                    4 => {
                        self.a.cmp(false, T0, X16);
                        self.a.csel(true, gp(0), X16, gp(0), Cond::Ne);
                    }
                    2 => self.a.bfi(true, gp(0), X16, 0, 16),
                    _ => self.a.bfi(true, gp(0), X16, 0, 8),
                }
            }
            (Op::Xadd, _) => {
                self.a.ldopal(s, 0, b, X16, a);
                if live != 0 {
                    self.a.add(true, T2, X16, b);
                    self.set_flags(live, ADD, s, T2, X16, Src::R(b));
                }
                self.write(&reg, s, X16);
            }
            (Op::Xchg, _) => {
                self.a.swpal(s, b, X16, a);
                self.write(&reg, s, X16);
            }
            // LOCK NOT: EOR with all ones (no flags)
            (Op::Not, _) => self.a.ldopal(s, 2, b, X16, a),
            // LOCK NEG: no LSE form; a CAS loop from a plain read (T1 = the old value, T2 = the
            // result: SUB's flags of 0 - old)
            (Op::Neg, _) => {
                self.a.ldr_uoff(s, T1, a, 0);
                let top = self.a.pos();
                self.a.sub(true, T2, ZR, T1);
                self.a.mov(true, X16, T1);
                self.a.casal(s, X16, T2, a);
                self.a.cmp(true, X16, T1);
                self.a.mov(true, T1, X16);
                let from = self.a.pos();
                self.a.bcond(Cond::Ne, from, top);
                if live != 0 {
                    self.set_flags(live, SUB, s, T2, ZR, Src::R(T1));
                }
            }
            (_, Some((op, kind, xf))) => {
                let rs = match xf {
                    1 => {
                        self.a.sub(true, T0, ZR, b);
                        T0
                    }
                    2 => {
                        self.a.orn(true, T0, ZR, b);
                        T0
                    }
                    _ => b,
                };
                self.a.ldopal(s, op, rs, X16, a);
                if live != 0 {
                    match i.op {
                        Op::Add | Op::Inc => self.a.add(true, T2, X16, b),
                        Op::Sub | Op::Dec => self.a.sub(true, T2, X16, b),
                        Op::And => self.a.and(true, T2, X16, b),
                        Op::Or => self.a.orr(true, T2, X16, b),
                        _ => self.a.eor(true, T2, X16, b),
                    }
                    let srcv = if matches!(i.op, Op::Inc | Op::Dec) {
                        Src::I(1)
                    } else {
                        Src::R(b)
                    };
                    self.set_flags(live, kind, s, T2, X16, srcv);
                }
            }
            _ => unreachable!(),
        }
        if let Some(p) = slow {
            let done = self.a.bcond_fwd(Cond::Al);
            let here = self.a.pos();
            self.a.fix_bcond(p, here);
            self.helper_inst(addr, i);
            let here = self.a.pos();
            self.a.fix_bcond(done, here);
        }
        if split {
            self.split_tail(addr, i, if a == X17 { ZR } else { X17 });
        }
        self.known = None;
        self.nzcv = None;
        true
    }

    // ---- instructions ----

    fn inst(&mut self, addr: u64, i: &Inst, live: u64) {
        self.mem_hint = None;
        if mmx::ends_run(i) {
            self.mmx_run = false;
            self.mmx_se = 0;
        }
        let s = i.size;
        let sf = s == 8;
        let [d, src, third] = i.ops;
        let next = addr + i.len as u64;
        let is_mem = |o: &Operand| matches!(o, Operand::Mem(_));
        if self.cfg.interp_only
            && !i.is_block_end()
            && (helper_ops().is_empty()
                || helper_ops()
                    .iter()
                    .any(|p| op_name(i).starts_with(p.as_str())))
        {
            return self.helper_inst(addr, i);
        }
        // VEX (AVX, AVX2, FMA, F16C, BMI): never the legacy forms' translations
        // VLDMXCSR/VSTMXCSR are the legacy forms (no vector register; one benchmark: 0.3 M
        // a minute through the helper, 10.27)
        if i.vex != 0 && !matches!(i.op, Op::Ldmxcsr | Op::Stmxcsr) {
            if self.cfg.interp_only || self.pool_helper.contains(&addr) || !self.avx(addr, i, live)
            {
                self.helper_inst(addr, i);
            }
            return;
        }
        if (i.lock || matches!(i.op, Op::Cmpxchg | Op::Xadd | Op::Xchg))
            && (is_mem(&d) || (i.op == Op::Xchg && is_mem(&src)))
            && self.atomic(addr, i, live)
        {
            return;
        }
        if crate::interp::mmx::is_mmx(i) {
            if self.cfg.interp_only || self.pool_helper.contains(&addr) {
                return self.helper_inst(addr, i);
            }
            self.mmx(addr, i);
            return;
        }
        if matches!(i.op, Op::Call | Op::CallInd)
            && let Some(&(_, d)) = self.direct.iter().find(|(a, _)| *a == addr)
        {
            let cont = !self.at_end(addr);
            return self.direct_call(addr, i, d, cont);
        }
        match i.op {
            // FWAIT with VMMATE_X86_FP_EXCEPTIONS: the interpreter delivers a pending x87
            // exception (a status flag its control word does not mask, fpx::x87_pending; the
            // words are current in memory at every instruction boundary)
            Op::Fwait
                if self.cfg.fp_exceptions != crate::fpx::Switch::Off && !self.cfg.interp_only =>
            {
                self.a.ldr_uoff(4, X16, ST, off::X87_CW_SW);
                self.a.lsr_imm(false, X17, X16, 16);
                self.a.orr_lsl(false, X17, X17, X16, 0);
                self.a.eor_lsr(false, X17, X17, X16, 0);
                self.a.tst_imm(false, X17, 0x3f);
                let stale = self.fop_stale;
                let skip = self.a.bcond_fwd(Cond::Eq);
                self.helper_inst(addr, i);
                let here = self.a.pos();
                self.a.fix_bcond(skip, here);
                self.fop_stale = stale;
            }
            Op::Pause if self.cfg.pause_isb => self.a.isb(),
            // PREFETCHh / PREFETCHW (Config::prefetch): one PRFUM, which never faults
            Op::Nop if i.size != 0 && self.cfg.prefetch => {
                if let Operand::Mem(m) = i.ops[0] {
                    let (b, off) = self.mem_addr(&m);
                    let op = match i.size {
                        crate::decode::PF_NTA => 1,
                        crate::decode::PF_T1 => 2,
                        crate::decode::PF_T2 => 4,
                        crate::decode::PF_W => 16,
                        _ => 0,
                    };
                    self.a.prfum(op, b, off);
                }
            }
            Op::Nop | Op::Pause | Op::Fwait => {}
            // MFENCE orders store→load, which TSO alone does not. Under TSO (hardware, or the
            // acquire/release and fence modes) LFENCE orders nothing more, and under hardware TSO
            // neither does SFENCE: its non-temporal stores are plain stores here. The software
            // modes keep SFENCE's DMB ISHST, since MASKMOVDQU's inline stores are plain STR in
            // every mode. LFENCE's "earlier instructions
            // completed" matters only around RDTSC (an ordered RDTSC emits the DMB, the
            // Op::Rdtsc arm; after RDTSC it is an ISB). Without TSO they are the load/load and
            // store/store barriers. An LFENCE or MFENCE that leaves out what an RDTSC after it
            // needs (the DMB ISH; with rdtsc_plain also the ISB before a plain read), and whose
            // next instruction in this block is not that RDTSC, records it in
            // CpuState::fence_owed, however many instructions and blocks the RDTSC is away; that
            // RDTSC pays for it
            Op::Fence if !self.cfg.fence_lite => self.a.dmb_ish(),
            Op::Fence => {
                let tso = self.cfg.tso != Tso::None;
                let owes = match i.size {
                    5 => tso || self.cfg.rdtsc_plain,
                    6 => self.cfg.rdtsc_plain,
                    _ => false,
                };
                // the next instruction is an RDTSC in this block: it emits the DMB itself
                let next_rdtsc = !self.at_end(addr) && {
                    let next = next as usize;
                    let room = (0x1000 - (next & 0xfff)).min(crate::decode::MAX_LEN);
                    // SAFETY: the block's next instruction (the fence does not end the block),
                    // whose bytes the translation decoded, up to its own 4 KiB page.
                    let b = unsafe { std::slice::from_raw_parts(next as *const u8, room) };
                    crate::decode::decode_mode(b, next as u64, self.cfg.bits32)
                        .is_ok_and(|n| n.op == Op::Rdtsc)
                };
                if owes && !next_rdtsc {
                    self.a.movz(false, X16, 1, 0);
                    self.a.str_uoff(1, X16, ST, off::FENCE_OWED);
                }
                match i.size {
                    5 if self.prev_rdtsc => {
                        // (without TSO LFENCE's load ordering too)
                        if !tso {
                            self.a.dmb_ishld();
                        }
                        self.a.isb();
                    }
                    5 if tso => {}
                    7 if self.cfg.tso == Tso::Hardware => {}
                    5 => self.a.dmb_ishld(),
                    7 => self.a.dmb_ishst(),
                    _ => self.a.dmb_ish(),
                }
            }
            Op::Mov => match (d, src) {
                (Operand::Gpr { num: dn, size: 8 }, Operand::Gpr { num: sn, size: 8 }) => {
                    self.a.mov(true, gp(dn), gp(sn))
                }
                (Operand::Gpr { num: dn, size: 4 }, Operand::Gpr { num: sn, size: 4 }) => {
                    self.a.mov(false, gp(dn), gp(sn))
                }
                (
                    Operand::Gpr {
                        num: dn,
                        size: sz @ (8 | 4),
                    },
                    Operand::Imm(v),
                ) => self.a.mov_imm(sz == 8, gp(dn), v as u64 & mask(sz)),
                (
                    Operand::Gpr {
                        num: dn,
                        size: sz @ (8 | 4),
                    },
                    Operand::Mem(m),
                ) => {
                    // (a load into its own base or index leaves AD a stale register's address)
                    self.ad_src = dn != m.base && dn != m.index;
                    self.ld(sz, gp(dn), &m);
                    self.ad_src = false;
                }
                (Operand::Mem(m), Operand::Gpr { num, .. }) => {
                    self.ad_src = true;
                    self.st(s, gp(num), &m);
                    self.ad_src = false;
                }
                (Operand::Mem(m), Operand::Imm(0)) => {
                    self.ad_src = true;
                    self.st(s, ZR, &m);
                    self.ad_src = false;
                }
                // (Config::narrow_fast: an 8/16-bit register or AH..BH into itself is nothing,
                // AH..BH into a low byte one BFXIL, a zero one BFI from XZR)
                (Operand::Gpr { size: 1 | 2, .. } | Operand::High8(_), _)
                    if self.cfg.narrow_fast && d == src => {}
                (Operand::Gpr { num, size: 1 }, Operand::High8(n)) if self.cfg.narrow_fast => {
                    self.a.bfm(true, gp(num), gp(n), 8, 15)
                }
                (Operand::Gpr { size: 1 | 2, .. } | Operand::High8(_), Operand::Imm(v))
                    if self.cfg.narrow_fast && v as u64 & mask(s) == 0 =>
                {
                    self.write(&d, s, ZR)
                }
                // (Config::narrow_fast: BFI takes the source's low bits itself)
                (
                    Operand::Gpr { size: 1 | 2, .. } | Operand::High8(_),
                    Operand::Gpr { num, .. },
                ) if self.cfg.narrow_fast => self.write(&d, s, gp(num)),
                _ => {
                    let v = self.read(&src, s, T0);
                    self.write(&d, s, v);
                }
            },
            Op::Movzx | Op::Movsx => {
                let ss = match src {
                    Operand::Gpr { size, .. } => size,
                    Operand::Mem(m) => m.size,
                    _ => 1,
                };
                let sx = i.op == Op::Movsx;
                match (Self::dst_reg(&d), src) {
                    (Some(rd), Operand::Mem(m)) => {
                        self.ld(ss, rd, &m);
                        if sx {
                            if s == 8 {
                                self.a.sxt(rd, rd, ss);
                            } else {
                                self.a.sbfm(false, rd, rd, 0, 8 * ss as u32 - 1);
                            }
                        }
                    }
                    // (Config::narrow_fast: AH..BH extracted straight into the destination)
                    (Some(rd), Operand::High8(n)) if self.cfg.narrow_fast => {
                        if sx {
                            self.a.sbfm(s == 8, rd, gp(n), 8, 15);
                        } else {
                            self.a.ubfx(false, rd, gp(n), 8, 8);
                        }
                    }
                    (Some(rd), Operand::Gpr { num, .. }) => {
                        if !sx {
                            self.a.uxt(rd, gp(num), ss);
                        } else if s == 8 {
                            self.a.sxt(rd, gp(num), ss);
                        } else {
                            self.a.sbfm(false, rd, gp(num), 0, 8 * ss as u32 - 1);
                        }
                    }
                    // (Config::narrow_fast: MOVSX into a 16-bit register sign-extends the source
                    // where it is, then inserts)
                    (None, Operand::Gpr { num, .. }) if self.cfg.narrow_fast && sx && s == 2 => {
                        self.a.sxt(T0, gp(num), ss);
                        self.write(&d, s, T0);
                    }
                    (None, Operand::High8(n)) if self.cfg.narrow_fast && sx && s == 2 => {
                        self.a.sbfx(false, T0, gp(n), 8, 8);
                        self.write(&d, s, T0);
                    }
                    _ => {
                        let v = self.read(&src, ss, T0);
                        if sx {
                            self.a.sxt(T0, v, ss);
                            self.write(&d, s, T0);
                        } else {
                            self.write(&d, s, v);
                        }
                    }
                }
            }
            Op::Movsxd => {
                let v = self.read(&src, 4, T0);
                match Self::dst_reg(&d) {
                    Some(rd) => self.a.sxt(rd, v, 4),
                    None => {
                        self.a.sxt(T0, v, 4);
                        self.write(&d, 8, T0);
                    }
                }
            }
            Op::Lea => {
                let Operand::Mem(m) = src else {
                    return self.helper_inst(addr, i);
                };
                match Self::dst_reg(&d) {
                    Some(rd) => self.lea_into(rd, s == 8 && !m.addr32, &m),
                    None => {
                        let (b, off) = self.mem_addr(&Mem {
                            seg: Seg::None,
                            ..m
                        });
                        let r = self.fold(b, off);
                        self.write(&d, s, r);
                    }
                }
            }
            Op::Xchg if !is_mem(&d) && !is_mem(&src) => {
                self.read_copy(&d, s, T0);
                self.read_copy(&src, s, T1);
                self.write(&d, s, T1);
                self.write(&src, s, T0);
            }
            Op::Bswap => match d {
                Operand::Gpr { num, size: 8 } => self.a.rev(true, gp(num), gp(num)),
                Operand::Gpr { num, size: 4 } => self.a.rev(false, gp(num), gp(num)),
                Operand::Gpr { num, .. } => self.a.bfi(true, gp(num), ZR, 0, 16),
                _ => self.helper_inst(addr, i),
            },
            Op::Cbw => match s {
                2 => {
                    self.a.sxt(X16, gp(0), 1);
                    self.a.bfi(true, gp(0), X16, 0, 16);
                }
                4 => self.a.sbfm(false, gp(0), gp(0), 0, 15),
                _ => self.a.sxt(gp(0), gp(0), 4),
            },
            Op::Cwd => match s {
                2 => {
                    self.a.sbfx(true, X16, gp(0), 15, 1);
                    self.a.bfi(true, gp(2), X16, 0, 16);
                }
                4 => self.a.asr_imm(false, gp(2), gp(0), 31),
                _ => self.a.asr_imm(true, gp(2), gp(0), 63),
            },
            Op::Push => {
                let mut v = match d {
                    Operand::Imm(x) => {
                        self.a.mov_imm(true, T0, x as u64);
                        T0
                    }
                    _ => self.read(&d, s, T0),
                };
                if v == gp(reg::RSP as u8) {
                    self.a.mov(true, T0, v);
                    v = T0;
                }
                // the store first, below RSP, then RSP (as every push of a return address
                // here): a faulting store leaves RSP as it was, so a handler that resumes runs
                // the instruction again from its own state (before, RSP was 8 low there);
                // Config::push_index: one pre-index STR, which leaves RSP as it was when it
                // faults (as push_return under Config::dispatch2)
                if self.cfg.push_index {
                    self.a.str_pre_sized(s, v, RSP_, -(s as i32));
                } else {
                    self.a.stur(s, v, RSP_, -(s as i32));
                    self.a.sub_imm(true, RSP_, RSP_, s as u32);
                }
            }
            Op::Pop if matches!(d, Operand::Mem(_)) => {
                // POP m: the store first, addressed with RSP after the pop, then RSP: a
                // faulting store leaves RSP as it was (the instruction restarts), as in the
                // interpreter
                let Operand::Mem(mut m) = d else {
                    unreachable!()
                };
                if m.base == reg::RSP as u8 {
                    m.disp = m.disp.wrapping_add(s as i64);
                }
                self.a.ldur(s, T0, RSP_, 0);
                self.write(&Operand::Mem(m), s, T0);
                self.a.add_imm(true, RSP_, RSP_, s as u32);
            }
            // Config::push_index: POP r64 (r32 in 32-bit code) is one post-index LDR into the
            // register (a faulting load leaves RSP as it was; a load into the guest register,
            // as MOV r, m does)
            Op::Pop
                if self.cfg.push_index
                    && matches!(d, Operand::Gpr { num, size } if num != reg::RSP as u8 && size == s && s >= 4) =>
            {
                let Operand::Gpr { num, .. } = d else {
                    unreachable!()
                };
                self.a.ldr_post_sized(s, gp(num), RSP_, s as i32);
            }
            Op::Pop => {
                self.a.ldur(s, T0, RSP_, 0);
                self.a.add_imm(true, RSP_, RSP_, s as u32);
                self.write(&d, s, T0);
            }
            Op::Leave if s == 8 || s == 4 => {
                self.a.mov(true, RSP_, gp(5));
                self.a.ldur(s, gp(5), RSP_, 0);
                self.a.add_imm(true, RSP_, RSP_, s as u32);
            }
            Op::Add | Op::Or | Op::And | Op::Sub | Op::Xor | Op::Cmp | Op::Test => {
                if i.lock && is_mem(&d) {
                    return self.helper_inst(addr, i);
                }
                // Config::zero_idiom: SUB of a register with itself is translated as XOR's: x - x
                // and x ^ x set the same flags (ZF and PF, the others clear, AF included: crate::
                // flags gives LOGIC AF 0, SUB (x ^ x ^ 0) & 0x10), so its record is LOGIC's of the
                // zeroed register, with no operand saved
                let as_xor;
                let i = if self.cfg.zero_idiom
                    && i.op == Op::Sub
                    && d == src
                    && matches!(d, Operand::Gpr { .. } | Operand::High8(_))
                {
                    as_xor = Inst { op: Op::Xor, ..*i };
                    &as_xor
                } else {
                    i
                };
                let writes = matches!(i.op, Op::Add | Op::Or | Op::And | Op::Sub | Op::Xor);
                // (Config::flags2: this one replaces a pending record, and may leave its own)
                let prior = self.f2;
                let f2 = self.f2_plan(i, live);
                self.f2 = None;
                if live == 0
                    && matches!(i.op, Op::Xor | Op::Sub)
                    && d == src
                    && let Some(rd) = Self::dst_reg(&d)
                {
                    self.a.movz(false, rd, 0, 0); // xor/sub reg,reg: zero idiom
                    if self.cfg.lazy_fault_flags {
                        self.f2_replace_drop(prior, None);
                    }
                    self.nzcv_live_from = None;
                    if self.cfg.carrier_edge_trim {
                        self.known = None;
                        self.nzcv = None;
                    }
                    return;
                }
                // Config::zero_idiom: an 8/16-bit register or AH..BH with itself whose flags no
                // one reads: its bits zeroed by one AND (the others merged, as x86 does), ahead of
                // Config::narrow_fast. With live flags the merge reads the old register anyway, so
                // the record's path below stays (its x^x and x-x are zero in every flag)
                let part = match d {
                    Operand::Gpr { num, size: 1 } => Some((gp(num), 0xffu64)),
                    Operand::Gpr { num, size: 2 } => Some((gp(num), 0xffff)),
                    Operand::High8(n) => Some((gp(n), 0xff00)),
                    _ => None,
                };
                if self.cfg.zero_idiom
                    && live == 0
                    && matches!(i.op, Op::Xor | Op::Sub)
                    && d == src
                    && let Some((rd, m)) = part
                {
                    assert!(self.a.and_imm(true, rd, rd, !m));
                    if self.cfg.lazy_fault_flags {
                        self.f2_replace_drop(prior, None);
                    }
                    self.nzcv_live_from = None;
                    if self.cfg.carrier_edge_trim {
                        self.known = None;
                        self.nzcv = None;
                    }
                    return;
                }
                // Config::narrow_fast, flags no one reads and no record planned: OR/XOR/AND of an
                // 8/16-bit register or AH..BH with an immediate is one 64-bit operation on the
                // guest register, the immediate placed in the field (AND's ones outside it), with
                // a MOV first when it does not encode; ADD/SUB of AH..BH with one below 16 (above
                // 0xf0: the other way) adds it at bit 8 and inserts the low 16 bits, whose low
                // byte is unchanged
                if self.cfg.narrow_fast
                    && live == 0
                    && f2.is_none()
                    && let Some((rd, m)) = part
                    && let Operand::Imm(v) = src
                {
                    let v = v as u64 & mask(s);
                    let field = v << m.trailing_zeros();
                    let wide = match i.op {
                        Op::Or | Op::Xor => Some(field),
                        Op::And => Some(field | !m),
                        _ => None,
                    };
                    let high = match (i.op, m) {
                        (Op::Add | Op::Sub, 0xff00) if v < 16 => Some((i.op == Op::Add, v)),
                        (Op::Add | Op::Sub, 0xff00) if v > 0xf0 => {
                            Some((i.op == Op::Sub, 0x100 - v))
                        }
                        _ => None,
                    };
                    if let Some(w) = wide {
                        let encoded = match i.op {
                            Op::Or => self.a.orr_imm(true, rd, rd, w),
                            Op::Xor => self.a.eor_imm(true, rd, rd, w),
                            _ => self.a.and_imm(true, rd, rd, w),
                        };
                        if !encoded {
                            self.a.mov_imm(true, T1, w);
                            match i.op {
                                Op::Or => self.a.orr(true, rd, rd, T1),
                                Op::Xor => self.a.eor(true, rd, rd, T1),
                                _ => self.a.and(true, rd, rd, T1),
                            }
                        }
                        if self.cfg.lazy_fault_flags {
                            self.f2_replace_drop(prior, None);
                        }
                        self.known = None;
                        self.f2_nz = None;
                        return;
                    }
                    if let Some((add, k)) = high {
                        if add {
                            self.a.add_imm(false, T2, rd, (k << 8) as u32);
                        } else {
                            self.a.sub_imm(false, T2, rd, (k << 8) as u32);
                        }
                        self.a.bfi(true, rd, T2, 0, 16);
                        if self.cfg.lazy_fault_flags {
                            self.f2_replace_drop(prior, None);
                        }
                        self.known = None;
                        self.f2_nz = None;
                        return;
                    }
                }
                // Config::narrow_fast, flags dead: an 8-bit ADD/SUB/AND/OR/XOR of registers one
                // of which is AH..BH reads that one through the second operand's LSR #8 (its low
                // byte is the register's bits 8..15, and the bits above do not reach the result's
                // low byte): ADD/AND/OR/XOR into AH..BH with the operands swapped; a register
                // with itself is read once
                if self.cfg.narrow_fast
                    && live == 0
                    && f2.is_none()
                    && writes
                    && s == 1
                    && !is_mem(&d)
                    && matches!(src, Operand::Gpr { .. } | Operand::High8(_))
                    && (matches!(d, Operand::High8(_)) || matches!(src, Operand::High8(_)))
                {
                    let reg = |o: &Operand| match *o {
                        Operand::High8(n) => (gp(n), true),
                        Operand::Gpr { num, .. } => (gp(num), false),
                        _ => unreachable!("a register operand"),
                    };
                    let ((x, xh), (y, yh)) = (reg(&d), reg(&src));
                    let (rn, rm, lsr) = if d == src {
                        self.a.ubfx(true, T0, x, 8, 8);
                        (T0, T0, false)
                    } else if yh {
                        let rn = if xh {
                            self.a.ubfx(true, T0, x, 8, 8);
                            T0
                        } else {
                            x
                        };
                        (rn, y, true)
                    } else if i.op != Op::Sub {
                        (y, x, true)
                    } else {
                        self.a.ubfx(true, T0, x, 8, 8);
                        (T0, y, false)
                    };
                    match (i.op, lsr) {
                        (Op::Add, true) => self.a.add_lsr(false, T2, rn, rm, 8),
                        (Op::Sub, true) => self.a.sub_lsr(false, T2, rn, rm, 8),
                        (Op::And, true) => self.a.and_lsr(false, T2, rn, rm, 8),
                        (Op::Or, true) => self.a.orr_lsr(false, T2, rn, rm, 8),
                        (_, true) => self.a.eor_lsr(false, T2, rn, rm, 8),
                        (Op::Add, false) => self.a.add(false, T2, rn, rm),
                        (Op::Sub, false) => self.a.sub(false, T2, rn, rm),
                        (Op::And, false) => self.a.and(false, T2, rn, rm),
                        (Op::Or, false) => self.a.orr(false, T2, rn, rm),
                        (_, false) => self.a.eor(false, T2, rn, rm),
                    }
                    self.write(&d, 1, T2);
                    if self.cfg.lazy_fault_flags {
                        self.f2_replace_drop(prior, None);
                    }
                    self.known = None;
                    self.f2_nz = None;
                    return;
                }
                let zeroed = (self.cfg.int_fast || self.cfg.zero_idiom)
                    && matches!(i.op, Op::Xor | Op::Sub)
                    && d == src
                    && Self::dst_reg(&d).is_some();
                if zeroed && let Some(rd) = Self::dst_reg(&d) {
                    // Config::int_fast: with live flags too, the register is zeroed first, so
                    // what follows (the same flags: x^x, x-x and 0^0, 0-0 agree in every one)
                    // depends on a MOVZ, never on the old value; AArch64 has no EOR-self zero
                    // idiom (DIV r32 after XOR EDX,EDX waited on the last remainder)
                    self.a.movz(false, rd, 0, 0);
                }
                if !writes && live == 0 && !is_mem(&d) && !is_mem(&src) {
                    if self.cfg.lazy_fault_flags {
                        self.f2_replace_drop(prior, None);
                    }
                    self.nzcv_live_from = None;
                    if self.cfg.carrier_edge_trim {
                        self.known = None;
                        self.nzcv = None;
                    }
                    return; // a compare nobody reads
                }
                // Config::v8_codegen (S3.3) + Config::lazy_fault_flags (S-2): TEST/CMP directly
                // before a single Jcc fused into one TBZ/TBNZ (single-bit mask or sign bit) or
                // CBZ/CBNZ (zero check)
                if let Some(cc) = self.fuse_jcc_cc
                    && live != 0
                    && matches!(i.op, Op::Test | Op::Cmp)
                    && (self.elide || (self.cfg.lazy_fault_flags && f2.is_some()))
                {
                    let lazy_f2 = self.cfg.lazy_fault_flags && f2.is_some();
                    let (b, neg) = (cc >> 1, cc & 1 != 0);
                    let fb = if i.op == Op::Test
                        && b == 2
                        && let Operand::Imm(raw_v) = src
                    {
                        let v = raw_v as u64 & mask(s);
                        if v != 0 && v.is_power_of_two() {
                            let bit = v.trailing_zeros();
                            match d {
                                Operand::Gpr { num, .. } => Some(FusedBr::Bit {
                                    r: gp(num),
                                    bit,
                                    nz: neg,
                                }),
                                Operand::High8(num) => Some(FusedBr::Bit {
                                    r: gp(num),
                                    bit: bit + 8,
                                    nz: neg,
                                }),
                                Operand::Mem(_) if lazy_f2 => {
                                    let r = self.read(&d, s, FS1);
                                    Some(FusedBr::Bit { r, bit, nz: neg })
                                }
                                Operand::Mem(_)
                                    if self.elide
                                        && !self.yc.has_dirty()
                                        && !self.yc.has_mm_dirty() =>
                                {
                                    let r = self.read(&d, s, T0);
                                    Some(FusedBr::Bit { r, bit, nz: neg })
                                }
                                _ => None,
                            }
                        } else {
                            None
                        }
                    } else if lazy_f2
                        && i.op == Op::Test
                        && b == 4
                        && let Operand::Imm(raw_v) = src
                        && (raw_v as u64 & (1u64 << (8 * s as u32 - 1))) != 0
                    {
                        let bit = 8 * s as u32 - 1;
                        match d {
                            Operand::Gpr { num, .. } => Some(FusedBr::Bit {
                                r: gp(num),
                                bit,
                                nz: !neg,
                            }),
                            Operand::High8(num) => Some(FusedBr::Bit {
                                r: gp(num),
                                bit: 15,
                                nz: !neg,
                            }),
                            Operand::Mem(_) => {
                                let r = self.read(&d, s, FS1);
                                Some(FusedBr::Bit { r, bit, nz: !neg })
                            }
                            _ => None,
                        }
                    } else if (i.op == Op::Test && src == d)
                        || (i.op == Op::Cmp && matches!(src, Operand::Imm(0)))
                    {
                        match (b, d) {
                            (2, Operand::Gpr { num, size }) if matches!(s, 4 | 8) && size == s => {
                                Some(FusedBr::Zero {
                                    r: gp(num),
                                    sf: s == 8,
                                    nz: neg,
                                })
                            }
                            (2, Operand::Mem(_))
                                if lazy_f2 && i.op == Op::Cmp && matches!(src, Operand::Imm(0)) =>
                            {
                                let r = self.read(&d, s, FS1);
                                Some(FusedBr::Zero {
                                    r,
                                    sf: s == 8,
                                    nz: neg,
                                })
                            }
                            (4, Operand::Gpr { num, .. }) => Some(FusedBr::Bit {
                                r: gp(num),
                                bit: 8 * s as u32 - 1,
                                nz: !neg,
                            }),
                            (4, Operand::High8(num)) => Some(FusedBr::Bit {
                                r: gp(num),
                                bit: 15,
                                nz: !neg,
                            }),
                            (4, Operand::Mem(_))
                                if lazy_f2 && i.op == Op::Cmp && matches!(src, Operand::Imm(0)) =>
                            {
                                let r = self.read(&d, s, FS1);
                                Some(FusedBr::Bit {
                                    r,
                                    bit: 8 * s as u32 - 1,
                                    nz: !neg,
                                })
                            }
                            _ => None,
                        }
                    } else {
                        None
                    };
                    if let Some(fb) = fb {
                        let next_f2 = if self.elide { None } else { f2 };
                        debug_assert!(!prior.is_some_and(|p| p.names(FOP)) || self.fop_stale);
                        if self.cfg.lazy_fault_flags {
                            self.f2_replace_drop(prior, next_f2);
                            if !next_f2.is_some_and(|p| p.names(FOP)) {
                                self.fop_clear_if_dirty();
                            }
                        } else {
                            self.fop_clear_if_dirty();
                        }
                        self.fused_br = Some(fb);
                        self.f2 = next_f2;
                        self.known = None;
                        self.nzcv = None;
                        self.f2_nz = None;
                        return;
                    }
                }
                // `Config::lazy_fault_flags` (T5 #2): non-fused lazy `TEST r/m, imm`,
                // `CMP r/m, 0`, and `TEST r, r` (sizes 1/2/4/8) skip result computation;
                // placed strictly before S-1's narrow 8-bit TEST path so non-fused `test al, 1`
                // and `test al, al` never fall into `FRES` or `ands_imm`.
                if self.cfg.lazy_fault_flags
                    && !self.carrier
                    && !self.elide
                    && let Some(p) = f2
                {
                    let handled = if p.is_test_imm()
                        || (i.op == Op::Cmp && matches!(src, Operand::Imm(0)) && p.res == p.src1)
                    {
                        if is_mem(&d) {
                            self.read(&d, s, FS1);
                        }
                        true
                    } else {
                        i.op == Op::Test
                            && d == src
                            && matches!(p.res, flags2::PLoc::R(r) if r != FRES)
                    };
                    if handled {
                        self.f2_replace_drop(prior, Some(p));
                        self.f2 = Some(p);
                        self.known = None;
                        self.nzcv = None;
                        self.f2_nz = None;
                        return;
                    }
                }
                // Config::v8_codegen (S3.2): narrow 8-bit TEST/AND with an encodable bitmask
                // immediate (Case A: elided into NZCV without UXTB/LSL; Case B: FLAGX pending
                // record directly into FRES, also setting NZCV when bit 7 is clear)
                if self.cfg.v8_codegen
                    && !self.carrier
                    && s == 1
                    && live != 0
                    && matches!(i.op, Op::Test | Op::And)
                    && let Operand::Imm(raw_v) = src
                {
                    let v = raw_v as u64 & 0xff;
                    if self.elide && (v & 0x80 == 0 || live & fl::SF == 0) {
                        let hit = match (i.op, d) {
                            (Op::Test, Operand::Gpr { num, size: 1 }) => {
                                self.a.tst_imm(false, gp(num), v)
                            }
                            (Op::Test, Operand::High8(num)) => {
                                self.a.tst_imm(false, gp(num), v << 8)
                            }
                            (Op::Test, Operand::Mem(_)) if a64::logical_imm(v, 32).is_some() => {
                                let a = self.read(&d, 1, T0);
                                let ok = self.a.tst_imm(false, a, v);
                                debug_assert!(ok);
                                true
                            }
                            (Op::And, Operand::Gpr { num, size: 1 })
                                if self.a.ands_imm(false, T2, gp(num), v) =>
                            {
                                self.write(&d, 1, T2);
                                true
                            }
                            _ => false,
                        };
                        if hit {
                            debug_assert!(!prior.is_some_and(|p| p.names(FOP)) || self.fop_stale);
                            if self.cfg.lazy_fault_flags {
                                self.f2_replace_drop(prior, None);
                            }
                            self.fop_clear_if_dirty();
                            self.known = None;
                            self.nzcv = Some(LOGIC);
                            self.f2_nz = None;
                            return;
                        }
                    } else if !self.elide
                        && i.op == Op::Test
                        && f2.is_some()
                        && a64::logical_imm(v, 32).is_some()
                        && matches!(d, Operand::Gpr { size: 1, .. } | Operand::Mem(_))
                    {
                        let a = match d {
                            Operand::Gpr { num, .. } => gp(num),
                            _ => self.read(&d, 1, T0),
                        };
                        if v & 0x80 == 0 {
                            let ok = self.a.ands_imm(false, FRES, a, v);
                            debug_assert!(ok);
                        } else {
                            let ok = self.a.and_imm(false, FRES, a, v);
                            debug_assert!(ok);
                            self.a.lsl_imm(true, X16, FRES, 56);
                            self.a.ands(true, ZR, X16, X16);
                        }
                        if !f2.is_some_and(|p| p.names(FOP)) {
                            debug_assert!(!prior.is_some_and(|p| p.names(FOP)) || self.fop_stale);
                            self.fop_clear_if_dirty();
                        }
                        self.known = None;
                        self.f2 = f2;
                        self.nzcv = Some(LOGIC);
                        self.f2_nz = None;
                        return;
                    }
                }
                let store = live != 0 && !self.elide && f2.is_none();
                // (Config::flagx: a memory operand is loaded where the pending record keeps
                // it, a second operand into FS2 before FS1 is written, so a faulting access
                // leaves the record before this instruction whole)
                let kept = |r| {
                    f2.is_some_and(|p| p.src1 == flags2::PLoc::R(r) || p.src2 == flags2::PLoc::R(r))
                };
                let b_kept = (is_mem(&src) && kept(FS2)).then(|| self.read(&src, s, FS2));
                if let Some(p) = &f2 {
                    self.f2_prep(p, &d);
                }
                // (Config::rmw_pend: a memory destination's record pending, its values saved
                // after the store; OR and XOR then leave NZCV alone, the consumer compares)
                let rmw = writes && is_mem(&d) && f2.is_some();
                // (registers the record before does not name: loaded and computed into, no
                // word after the store)
                let direct = rmw && f2.is_some_and(|p| Self::rmw_direct(&p, prior));
                let reg_of = |l| match l {
                    flags2::PLoc::R(r) => Some(r),
                    _ => None,
                };
                // Sizes 4/8 with live flags use the flag-setting form, so the next instruction
                // can consume NZCV directly.
                let nz = live != 0 && s >= 4 && !(rmw && matches!(i.op, Op::Or | Op::Xor));
                // (Config::narrow_fast: an 8/16-bit register operation whose flags no one reads
                // computes from the registers as they are; its result's low bits are the same)
                let raw = self.cfg.narrow_fast && live == 0 && writes && s < 4 && !is_mem(&src);
                let a = match d {
                    Operand::Gpr { num, .. } if raw => gp(num),
                    _ => self.read(
                        &d,
                        s,
                        match f2 {
                            Some(p) if direct => reg_of(p.src1).unwrap_or(T0),
                            _ if is_mem(&d) && !writes && kept(FS1) => FS1,
                            _ => T0,
                        },
                    ),
                };
                let rd = match Self::dst_reg(&d) {
                    _ if direct => f2.and_then(|p| reg_of(p.res)).unwrap_or(T2),
                    // (the zeroed register is the result: a LOGIC record saves no operand)
                    Some(r) if zeroed && i.op == Op::Xor => r,
                    Some(r) if writes && !store => r,
                    // (Config::flags2: CMP's and TEST's result kept for the record)
                    _ if !writes && f2.is_some() => FRES,
                    // only flag-setting forms treat register 31 as ZR (elsewhere it is SP)
                    _ if !writes && !store && nz => ZR,
                    _ => T2,
                };
                let imm = if let Operand::Imm(v) = src {
                    Some(v as u64 & mask(s))
                } else {
                    None
                };
                let kind = match i.op {
                    Op::Add => ADD,
                    Op::Sub | Op::Cmp => SUB,
                    _ => LOGIC,
                };
                if i.op == Op::Cmp && s < 4 && live != 0 && self.elide {
                    // an 8/16-bit CMP whose only reader is the next Jcc/SETcc/CMOVcc: NZCV from
                    // the operands shifted to the top, no result and no lazy-flags store
                    let sh = 64 - 8 * s as u32;
                    self.a.lsl_imm(true, X16, a, sh);
                    match imm {
                        Some(v) => self.a.mov_imm(true, X17, v << sh),
                        None => {
                            let b = self.read(&src, s, T1);
                            self.a.lsl_imm(true, X17, b, sh);
                        }
                    }
                    self.a.subs(true, ZR, X16, X17);
                    if self.cfg.lazy_fault_flags {
                        self.f2_replace_drop(prior, None);
                    }
                    self.known = None;
                    self.nzcv = Some(SUB);
                    return;
                }
                let mut done = false;
                if let Some(v) = imm {
                    done = match i.op {
                        Op::Add | Op::Sub | Op::Cmp if v < 4096 => {
                            match (i.op == Op::Add, nz) {
                                (true, false) => self.a.add_imm(sf, rd, a, v as u32),
                                (true, true) => self.a.adds_imm(sf, rd, a, v as u32),
                                (false, false) => self.a.sub_imm(sf, rd, a, v as u32),
                                (false, true) => self.a.subs_imm(sf, rd, a, v as u32),
                            }
                            true
                        }
                        Op::And | Op::Test => {
                            if nz {
                                self.a.ands_imm(sf, rd, a, v)
                            } else {
                                self.a.and_imm(sf, rd, a, v)
                            }
                        }
                        Op::Or => self.a.orr_imm(sf, rd, a, v),
                        Op::Xor => self.a.eor_imm(sf, rd, a, v),
                        _ => false,
                    };
                    if done && nz && matches!(i.op, Op::Or | Op::Xor) {
                        self.a.ands(sf, ZR, rd, rd);
                    }
                }
                let b = if done {
                    Src::I(imm.unwrap_or(0))
                } else {
                    let b = match src {
                        Operand::Gpr { num, .. } if raw => gp(num),
                        _ => b_kept.unwrap_or_else(|| self.read(&src, s, T1)),
                    };
                    match i.op {
                        Op::Add if nz => self.a.adds(sf, rd, a, b),
                        Op::Add => self.a.add(sf, rd, a, b),
                        Op::Sub | Op::Cmp if nz => self.a.subs(sf, rd, a, b),
                        Op::Sub | Op::Cmp => self.a.sub(sf, rd, a, b),
                        Op::And | Op::Test if nz => self.a.ands(sf, rd, a, b),
                        Op::And | Op::Test => self.a.and(sf, rd, a, b),
                        Op::Or => self.a.orr(sf, rd, a, b),
                        // (the register zeroed above, its own destination: nothing to compute)
                        Op::Xor if zeroed && rd == a && b == a => {}
                        _ => self.a.eor(sf, rd, a, b),
                    }
                    if nz && matches!(i.op, Op::Or | Op::Xor) {
                        self.a.ands(sf, ZR, rd, rd);
                    }
                    Src::R(b)
                };
                // (a memory destination's store before the flags, as ADC's: the flags at its
                // fault are the ones before the instruction)
                let early = writes && is_mem(&d);
                if early {
                    self.write_rmw(&d, s, rd);
                }
                if rmw
                    && !direct
                    && let Some(p) = f2
                {
                    let k = self.a.tag(cause::FLAGS);
                    if let Some(r) = reg_of(p.src1) {
                        self.a.mov(sf, r, a);
                    }
                    if let Some(r) = reg_of(p.res) {
                        self.a.mov(sf, r, T2);
                    }
                    self.a.untag(k);
                }
                if f2.is_some() {
                    // (Config::flagx: an 8/16-bit result zero-extended, as the record holds it)
                    if s < 4 && rd == FRES {
                        let k = self.a.tag(cause::FLAGS);
                        self.a.uxt(FRES, FRES, s);
                        self.a.untag(k);
                    }
                    if self.cfg.lazy_fault_flags {
                        self.f2_replace_drop(prior, f2);
                    }
                    self.known = None;
                    if f2.is_some_and(|p| p.names(FOP)) {
                        self.fop_stale = true;
                    }
                    self.f2 = f2;
                } else {
                    self.set_flags(live, kind, s, rd, a, b);
                    if self.cfg.lazy_fault_flags && (live == 0 || self.elide) {
                        self.f2_replace_drop(prior, None);
                    }
                }
                if nz {
                    self.nzcv = Some(kind);
                } else if live != 0 && kind != LOGIC && s < 4 {
                    // 8/16-bit ADD/SUB/CMP (`cmp cl, 10`): both operands shifted to the top, so
                    // the 64-bit ADDS/SUBS sets N, Z, C and V exactly as the narrow x86
                    // operation (a following Jcc/SETcc/CMOVcc reads NZCV; no lazy-flags store
                    // when that is the only consumer, `nz_kind`)
                    let sh = 64 - 8 * s as u32;
                    self.a.lsl_imm(true, X16, a, sh);
                    match b {
                        Src::I(v) => self.a.mov_imm(true, X17, v << sh),
                        Src::R(r) => self.a.lsl_imm(true, X17, r, sh),
                    }
                    if kind == ADD {
                        self.a.adds(true, ZR, X16, X17);
                    } else {
                        self.a.subs(true, ZR, X16, X17);
                    }
                    self.nzcv = Some(kind);
                } else if live != 0 && kind == LOGIC && s < 4 {
                    // 8/16-bit TEST/AND/OR/XOR (`test al, al`): N and Z of the narrow result
                    // from its bits shifted to the top; TST leaves C and V clear, as x86 does
                    self.a.lsl_imm(true, X16, rd, 64 - 8 * s as u32);
                    self.a.ands(true, ZR, X16, X16);
                    self.nzcv = Some(LOGIC);
                }
                if writes && rd == T2 && !early {
                    self.write_rmw(&d, s, T2);
                }
                self.f2_nz = (self.f2.is_some() && nz).then_some(self.a.code.len());
            }
            Op::Adc | Op::Sbb => {
                if i.lock && is_mem(&d) {
                    return self.helper_inst(addr, i);
                }
                if self.carrier {
                    return self.adc_sbb_nzcv(i, live);
                }
                let c = self.cond(2);
                self.a.cset(true, T2, c);
                let a = self.read(&d, s, T0);
                let b = self.read(&src, s, T1);
                if i.op == Op::Adc {
                    self.a.add(sf, X16, a, b);
                    self.a.add(sf, X16, X16, T2);
                } else {
                    self.a.sub(sf, X16, a, b);
                    self.a.sub(sf, X16, X16, T2);
                }
                // a memory destination is stored first: the store can fault, and the instruction
                // is then run again (a guest handler that continues, smc_fault's SMC_STEP) from
                // the flags of that moment, whose carry is this one's input (a register
                // destination may be an operand the flags record: written last)
                let mem = is_mem(&d);
                if mem {
                    self.write_rmw(&d, s, X16);
                }
                self.set_flags(
                    live,
                    if i.op == Op::Adc { ADC } else { SBB },
                    s,
                    X16,
                    a,
                    Src::R(b),
                );
                if !mem {
                    self.write_rmw(&d, s, X16);
                }
            }
            Op::Inc | Op::Dec => {
                if i.lock && is_mem(&d) {
                    return self.helper_inst(addr, i);
                }
                // (Config::rmw_pend: CF saved, the operand into FS1, the record pending)
                if let Some(p) = self.f2_plan_incdec(i, live) {
                    if live & fl::CF != 0 {
                        self.save_cf();
                    }
                    let prior = self.f2.take();
                    let inc = i.op == Op::Inc;
                    let reg_of = |l| match l {
                        flags2::PLoc::R(r) => r,
                        _ => unreachable!("INC and DEC keep their values in registers"),
                    };
                    let (res, src1) = (reg_of(p.res), reg_of(p.src1));
                    let mem = is_mem(&d);
                    // (a memory operand: loaded and computed into the record's registers when
                    // the record before names neither, else saved there after the store)
                    let direct = mem && Self::rmw_direct(&p, prior);
                    let (a, rd) = if !mem {
                        let k = self.a.tag(cause::FLAGS);
                        self.a.mov(sf, FS1, res);
                        self.a.untag(k);
                        (res, res)
                    } else if direct {
                        (self.read(&d, s, src1), res)
                    } else {
                        (self.read(&d, s, T0), T2)
                    };
                    if inc {
                        self.a.adds_imm(sf, rd, a, 1);
                    } else {
                        self.a.subs_imm(sf, rd, a, 1);
                    }
                    if mem {
                        self.write_rmw(&d, s, rd);
                    }
                    if mem && !direct {
                        let k = self.a.tag(cause::FLAGS);
                        self.a.mov(sf, src1, a);
                        self.a.mov(sf, res, T2);
                        self.a.untag(k);
                    }
                    self.known = None;
                    if p.names(FOP) {
                        self.fop_stale = true;
                    }
                    self.f2 = Some(p);
                    self.nzcv = Some(p.kind);
                    self.f2_nz = Some(self.a.code.len());
                    return;
                }
                // (Config::rmw_pend: f2_keeps let a pending record through; this form leaves
                // none of its own: dropped when no flag is read after it, else written now,
                // into FOP and FS2, which that record does not name)
                let dead_prior = if live == 0 {
                    self.f2.take()
                } else {
                    self.f2_canon();
                    None
                };
                // (Config::narrow_fast, flags dead: an 8/16-bit register from where it is, AH..BH
                // by 0x100 at bit 8 and its low 16 bits inserted, whose low byte is unchanged)
                if self.cfg.narrow_fast
                    && live == 0
                    && let Some((r, lsb)) = match d {
                        Operand::Gpr { num, size: 1 | 2 } => Some((gp(num), 0)),
                        Operand::High8(n) => Some((gp(n), 8)),
                        _ => None,
                    }
                {
                    if i.op == Op::Inc {
                        self.a.add_imm(false, T2, r, 1 << lsb);
                    } else {
                        self.a.sub_imm(false, T2, r, 1 << lsb);
                    }
                    if lsb == 8 {
                        self.a.bfi(true, r, T2, 0, 16);
                    } else {
                        self.write(&d, s, T2);
                    }
                    if self.cfg.lazy_fault_flags {
                        self.f2_replace_drop(dead_prior, None);
                    }
                    self.known = None;
                    return;
                }
                // CF alone live after it (the flag it keeps), the record before it in place: that
                // record stays, CF and all (X86-ABI-3 F3 cost: `shl; vmovups (mem); inc; dec;
                // jnz` saved the SHL's CF into RFLAGS in every iteration)
                // (under Config::fault_flags only: with it off the code is main's)
                let keep =
                    self.cfg.fault_flags && live == fl::CF && self.known.is_some() && !self.elide;
                if keep {
                    let a = self.read(&d, s, T0);
                    let rd = Self::dst_reg(&d).unwrap_or(T2);
                    if i.op == Op::Inc {
                        self.a.add_imm(sf, rd, a, 1);
                    } else {
                        self.a.sub_imm(sf, rd, a, 1);
                    }
                    if rd == T2 {
                        self.write_rmw(&d, s, T2);
                    }
                    return;
                }
                if live & fl::CF != 0 {
                    self.save_cf();
                }
                let a = self.read(&d, s, T0);
                let nz = live != 0 && s >= 4;
                let store = live != 0 && !self.elide;
                let rd = match Self::dst_reg(&d) {
                    Some(r) if !store => r,
                    _ => T2,
                };
                match (i.op == Op::Inc, nz) {
                    (true, true) => self.a.adds_imm(sf, rd, a, 1),
                    (true, false) => self.a.add_imm(sf, rd, a, 1),
                    (false, true) => self.a.subs_imm(sf, rd, a, 1),
                    (false, false) => self.a.sub_imm(sf, rd, a, 1),
                }
                let kind = if i.op == Op::Inc { INC } else { DEC };
                // (a memory destination's store before the flags, as ADC's)
                let mem = is_mem(&d);
                if mem {
                    self.write_rmw(&d, s, T2);
                }
                self.set_flags(live, kind, s, rd, a, Src::I(1));
                if self.cfg.lazy_fault_flags {
                    self.f2_replace_drop(dead_prior, None);
                }
                if rd == T2 && !mem {
                    self.write_rmw(&d, s, T2);
                }
                if nz {
                    self.nzcv = Some(kind);
                }
            }
            Op::Neg => {
                if i.lock && is_mem(&d) {
                    return self.helper_inst(addr, i);
                }
                // (Config::narrow_fast, flags dead: an 8/16-bit register negated where it is)
                if self.cfg.narrow_fast
                    && live == 0
                    && let Operand::Gpr { num, size: 1 | 2 } = d
                {
                    self.a.sub(false, T2, ZR, gp(num));
                    self.write(&d, s, T2);
                    self.known = None;
                    return;
                }
                let a = self.read(&d, s, T0);
                let nz = live != 0 && s >= 4;
                let store = live != 0 && !self.elide;
                let rd = match Self::dst_reg(&d) {
                    Some(r) if !store => r,
                    _ => T2,
                };
                if nz {
                    self.a.subs(sf, rd, ZR, a);
                } else {
                    self.a.sub(sf, rd, ZR, a);
                }
                // (a memory destination's store before the flags, as ADC's)
                let mem = is_mem(&d);
                if mem {
                    self.write_rmw(&d, s, T2);
                }
                self.set_flags(live, SUB, s, rd, ZR, Src::R(a));
                if rd == T2 && !mem {
                    self.write_rmw(&d, s, T2);
                }
                if nz {
                    self.nzcv = Some(SUB);
                }
            }
            Op::Not => {
                if i.lock && is_mem(&d) {
                    return self.helper_inst(addr, i);
                }
                // (Config::narrow_fast: an 8/16-bit register or AH..BH inverted in place, one EOR
                // of its field)
                if self.cfg.narrow_fast
                    && let Some((r, m)) = match d {
                        Operand::Gpr { num, size: 1 } => Some((gp(num), 0xffu64)),
                        Operand::Gpr { num, size: 2 } => Some((gp(num), 0xffff)),
                        Operand::High8(n) => Some((gp(n), 0xff00)),
                        _ => None,
                    }
                {
                    assert!(self.a.eor_imm(true, r, r, m));
                    return;
                }
                let a = self.read(&d, s, T0);
                let rd = Self::dst_reg(&d).unwrap_or(T2);
                self.a.orn(sf, rd, ZR, a);
                if rd == T2 {
                    self.write_rmw(&d, s, T2);
                }
            }
            Op::Imul if s >= 4 && live != 0 => {
                // flags live: CF = OF = the signed product does not fit
                let prior = self.f2;
                self.f2 = None;
                let (x, y) = if third == Operand::None {
                    (d, src)
                } else {
                    (src, third)
                };
                if let Some(p) = self.f2_plan_imul(i, live) {
                    // Load any memory source FIRST (before f2_prep writes FS1) so a faulting
                    // load preserves the prior state record (statemap::check memory-first rule).
                    let rb_mem = if third == Operand::None && is_mem(&src) {
                        Some(self.read(&src, s, FS2))
                    } else {
                        None
                    };
                    let ra_mem = if third != Operand::None && is_mem(&src) {
                        Some(self.read(&src, s, FS1))
                    } else {
                        None
                    };
                    if third == Operand::None {
                        self.f2_prep(&p, &d);
                    } else if !is_mem(&src) {
                        self.f2_prep(&p, &src);
                    }
                    let rd = Self::dst_reg(&d).expect("f2_plan_imul requires 32/64-bit GPR");
                    let ra = ra_mem.unwrap_or_else(|| self.read(&x, s, T0));
                    let rb = rb_mem.unwrap_or_else(|| self.read(&y, s, T1));
                    if self.imul_next_of && self.imul_next_dst & p.guests == 0 {
                        if sf {
                            self.a.mul(true, T2, ra, rb);
                            self.a.smulh(X16, ra, rb);
                            self.a.asr_imm(true, X17, T2, 63);
                            self.a.cmp(true, X16, X17);
                        } else {
                            self.a.smull(T2, ra, rb);
                            self.a.sxt(X17, T2, 4);
                            self.a.cmp(true, X17, T2);
                        }
                        self.write(&d, s, T2);
                        self.f2_replace_drop(prior, Some(p));
                        self.nzcv = Some(NZ_MUL_OV);
                        self.f2_nz = Some(self.a.code.len());
                    } else {
                        self.a.mul(sf, rd, ra, rb);
                        self.f2_replace_drop(prior, Some(p));
                        self.nzcv = None;
                        self.f2_nz = None;
                    }
                    self.known = None;
                    self.f2 = Some(p);
                    return;
                }
                let ra = self.read(&x, s, T0);
                let rb = self.read(&y, s, T1);
                if sf {
                    self.a.mul(true, T2, ra, rb);
                    self.a.smulh(X16, ra, rb);
                    self.a.asr_imm(true, X17, T2, 63);
                    self.a.cmp(true, X16, X17);
                } else {
                    self.a.smull(T2, ra, rb);
                    self.a.sxt(X17, T2, 4);
                    self.a.cmp(true, X17, T2);
                }
                if self.cfg.v8_codegen && !self.carrier && self.elide {
                    // (Config::v8_codegen S3.1: only consumer reads OF through NZCV)
                    self.write(&d, s, T2);
                    if self.cfg.lazy_fault_flags {
                        self.f2_replace_drop(prior, None);
                    }
                    self.known = None;
                    self.nzcv = Some(NZ_MUL_OV);
                } else {
                    self.a.cset(false, X17, Cond::Ne);
                    self.mul_flags(T2, s);
                    self.write(&d, s, T2);
                }
            }
            Op::Imul if live == 0 => {
                let prior = self.f2.take();
                let (x, y) = if third == Operand::None {
                    (d, src)
                } else {
                    (src, third)
                };
                let ra = self.read(&x, s, T0);
                let rb = self.read(&y, s, T1);
                let rd = Self::dst_reg(&d).unwrap_or(T2);
                self.a.mul(sf, rd, ra, rb);
                if rd == T2 {
                    self.write(&d, s, T2);
                }
                if self.cfg.lazy_fault_flags {
                    self.f2_replace_drop(prior, None);
                }
            }
            Op::Shl | Op::Shr | Op::Sar => match src {
                Operand::Imm(c) => {
                    let c = (c as u64 & if sf { 63 } else { 31 }) as u32;
                    if c == 0 {
                        if let Operand::Gpr { num, size: 4 } = d {
                            self.a.mov(false, gp(num), gp(num));
                        }
                        return;
                    }
                    let prior = self.f2;
                    self.f2 = None;
                    if let Some(p) = self.f2_plan_shift(i, live, c) {
                        let rd = Self::dst_reg(&d).expect("f2_plan_shift requires 32/64-bit GPR");
                        self.f2_prep(&p, &d);
                        match i.op {
                            Op::Shl => self.a.lsl_imm(sf, rd, rd, c),
                            Op::Shr => self.a.lsr_imm(sf, rd, rd, c),
                            _ => self.a.asr_imm(sf, rd, rd, c),
                        }
                        self.f2_replace_drop(prior, Some(p));
                        self.known = None;
                        self.f2 = Some(p);
                        self.nzcv = None;
                        self.f2_nz = None;
                        return;
                    }
                    let a = self.read(&d, s, T0);
                    let store = live != 0 && !self.elide;
                    let rd = match Self::dst_reg(&d) {
                        Some(r) if !store => r,
                        _ => T2,
                    };
                    match (i.op, s) {
                        (Op::Shl, _) => self.a.lsl_imm(sf, rd, a, c),
                        (Op::Shr, _) => self.a.lsr_imm(sf, rd, a, c),
                        (_, 8) | (_, 4) => self.a.asr_imm(sf, rd, a, c),
                        _ => {
                            self.a.sxt(rd, a, s);
                            self.a.asr_imm(true, rd, rd, c);
                        }
                    }
                    let kind = match i.op {
                        Op::Shl => SHL,
                        Op::Shr => SHR,
                        _ => SAR,
                    };
                    // (a memory destination's store before the flags, as ADC's)
                    let mem = is_mem(&d);
                    if mem {
                        self.write(&d, s, T2);
                    }
                    self.set_flags(live, kind, s, rd, a, Src::I(c as u64));
                    if self.cfg.lazy_fault_flags && (live == 0 || self.elide) {
                        self.f2_replace_drop(prior, None);
                    }
                    if rd == T2 && !mem {
                        self.write(&d, s, T2);
                    }
                }
                _ if live == 0 => {
                    let a = self.read(&d, s, T0);
                    let rd = Self::dst_reg(&d).unwrap_or(T2);
                    self.a.and_imm(false, X17, gp(1), if sf { 63 } else { 31 });
                    match (i.op, s) {
                        (Op::Shl, _) => self.a.lslv(sf, rd, a, X17),
                        (Op::Shr, _) => self.a.lsrv(sf, rd, a, X17),
                        (_, 8) | (_, 4) => self.a.asrv(sf, rd, a, X17),
                        _ => {
                            self.a.sbfm(false, T2, a, 0, 8 * s as u32 - 1);
                            self.a.asrv(false, T2, T2, X17);
                        }
                    }
                    if rd == T2 {
                        self.write(&d, s, T2);
                    }
                }
                _ => self.shift_cl(i, live),
            },
            Op::Rol | Op::Ror
                if live == 0 && s <= 2 && matches!(src, Operand::Imm(_)) && !i.lock =>
            {
                // 8/16-bit rotate (ror ax, 8 = byte swap): replicate the value and shift.
                let Operand::Imm(c) = src else { return };
                let bits = 8 * s as u32;
                let c = (c as u64 & 31) as u32 % bits;
                if c == 0 {
                    return;
                }
                let r = if i.op == Op::Ror { c } else { bits - c };
                let a = self.read_copy(&d, s, T0);
                self.a.orr_lsl(true, T1, a, a, bits);
                self.a.lsr_imm(true, T1, T1, r);
                self.write(&d, s, T1);
            }
            Op::Mul | Op::Imul1 if s == 8 || s == 4 => {
                // RDX:RAX = RAX * src (flags are dead)
                let b = self.read(&d, s, T1);
                let signed = i.op == Op::Imul1;
                if s == 8 {
                    if signed {
                        self.a.smulh(X17, gp(0), b);
                    } else {
                        self.a.umulh(X17, gp(0), b);
                    }
                    self.a.mul(true, X16, gp(0), b);
                    self.a.mov(true, gp(0), X16);
                    self.a.mov(true, gp(2), X17);
                } else {
                    if signed {
                        self.a.smull(X16, gp(0), b);
                    } else {
                        self.a.umull(X16, gp(0), b);
                    }
                    self.a.mov(false, gp(0), X16);
                    self.a.lsr_imm(true, gp(2), X16, 32);
                }
                self.known = None;
                if live != 0 {
                    // CF = OF = the high half is significant
                    match (s, signed) {
                        (8, false) | (4, false) => self.a.cmp_imm(true, gp(2), 0),
                        (8, true) => {
                            self.a.asr_imm(true, X17, gp(0), 63);
                            self.a.cmp(true, gp(2), X17);
                        }
                        _ => {
                            self.a.sxt(X17, X16, 4);
                            self.a.cmp(true, X17, X16);
                        }
                    }
                    self.a.cset(false, X17, Cond::Ne);
                    self.mul_flags(gp(0), s);
                }
            }
            // MUL / IMUL r/m8: AX = AL * r/m8 (games run both:
            // x86-emulator.md 10.27); CF = OF = the high byte is significant, SF/ZF/PF of
            // AL as crate::interp's mul_flags
            Op::Mul | Op::Imul1 if s == 1 => {
                let signed = i.op == Op::Imul1;
                let b = self.read(&d, 1, T1);
                if signed {
                    self.a.sxt(X16, gp(0), 1);
                    self.a.sxt(X17, b, 1);
                } else {
                    self.a.uxt(X16, gp(0), 1);
                    self.a.uxt(X17, b, 1);
                }
                self.a.mul(true, X16, X16, X17);
                self.a.bfi(true, gp(0), X16, 0, 16);
                self.known = None;
                if live != 0 {
                    if signed {
                        self.a.sxt(X17, X16, 1);
                        self.a.cmp(true, X17, X16);
                    } else {
                        self.a.cmp_imm(true, X16, 0xff);
                    }
                    self.a
                        .cset(false, X17, if signed { Cond::Ne } else { Cond::Hi });
                    self.mul_flags(gp(0), 1);
                }
            }
            Op::Div | Op::Idiv if s == 8 || s == 4 => self.div(addr, i),
            Op::Bsf | Op::Bsr if matches!(s, 2 | 4 | 8) && matches!(d, Operand::Gpr { .. }) => {
                self.bit_scan(i, live)
            }
            // BT with a register bit offset into memory (a bit string: the offset also selects
            // the element) only where loads need no ordering of their own; LOCK BTS/BTR/BTC on
            // memory in every mode (one acquire-release LSE atomic)
            Op::Bt | Op::Bts | Op::Btr | Op::Btc
                if s >= 2
                    && if i.lock {
                        self.cfg.lock_inline && is_mem(&d) && i.op != Op::Bt
                    } else {
                        !(is_mem(&d) && !matches!(src, Operand::Imm(_)))
                            || matches!(self.cfg.tso, Tso::None | Tso::Hardware)
                    } =>
            {
                self.bit_test(addr, i, live);
            }
            // (Config::flags_nzcv: through the NZCV carrier)
            Op::Lahf if self.flags_nzcv_on() => {
                let held = self.nz_cur;
                self.carrier_out(held);
                self.carrier_save();
                let k = self.a.tag(cause::FLAGS);
                self.flags_from_carrier(X17, false);
                self.a.orr_imm(false, X17, X17, 2);
                self.a.bfi(true, gp(0), X17, 8, 8);
                self.a.untag(k);
            }
            Op::Sahf if self.flags_nzcv_on() => {
                // (OF kept when it is read: V of the carrier)
                let of = live & fl::OF != 0;
                if of {
                    let held = self.nz_cur;
                    self.carrier_out(held);
                    self.a.mrs_nzcv(X17);
                }
                let k = self.a.tag(cause::FLAGS);
                self.a.ubfx(false, T1, gp(0), 8, 8);
                self.nzcv_record(T1, of.then_some((X17, 28)));
                self.a.untag(k);
            }
            Op::Pushf if self.flags_nzcv_on() => {
                let held = self.nz_cur;
                self.carrier_out(held);
                self.carrier_save();
                let k = self.a.tag(cause::FLAGS);
                self.a.ldr_uoff(8, T0, ST, off::RFLAGS);
                self.a.mov_imm(true, T1, fl::ARITH);
                self.a.bic(true, T0, T0, T1);
                self.flags_from_carrier(X17, true);
                self.a.orr(true, T0, T0, X17);
                // (bit 1 reads as one, as CpuState::rflags gives it)
                self.a.orr_imm(true, T0, T0, 2);
                self.a.untag(k);
                // (the store first, then RSP, as PUSH)
                if self.cfg.push_index {
                    self.a.str_pre_sized(s, T0, RSP_, -(s as i32));
                } else {
                    self.a.stur(s, T0, RSP_, -(s as i32));
                    self.a.sub_imm(true, RSP_, RSP_, s as u32);
                }
            }
            // (TF set: the helper, which kicks the thread for the trap)
            Op::Popf if self.flags_nzcv_on() && !self.cfg.single_step => {
                self.a.ldur(s, T0, RSP_, 0);
                let slow = self.a.tbz_fwd(true, T0, 8);
                let k = self.a.tag(cause::FLAGS);
                self.a.add_imm(true, RSP_, RSP_, s as u32);
                let w = fl::ARITH | fl::DF | fl::TF | if s >= 4 { fl::AC | fl::ID } else { 0 };
                self.a.ldr_uoff(8, X16, ST, off::RFLAGS);
                self.a.mov_imm(true, X17, w);
                self.a.bic(true, X16, X16, X17);
                self.a.and(true, X17, T0, X17);
                self.a.orr(true, X16, X16, X17);
                self.a.str_uoff(8, X16, ST, off::RFLAGS);
                self.nzcv_record(T0, Some((T0, 11)));
                self.a.untag(k);
                let done = self.a.bcond_fwd(Cond::Al);
                let here = self.a.pos();
                self.a.fix_tbz(slow, here);
                self.helper_inst(addr, i);
                let here = self.a.pos();
                self.a.fix_bcond(done, here);
                self.known = None;
                self.nzcv_live_from = None;
                self.nzcv = None;
            }
            // (Config::flags_nzcv: through the NZCV carrier)
            Op::Lahf if self.flags_nzcv_on() => {
                let held = self.nz_cur;
                self.carrier_out(held);
                self.carrier_save();
                let k = self.a.tag(cause::FLAGS);
                self.flags_from_carrier(X17, false);
                self.a.orr_imm(false, X17, X17, 2);
                self.a.bfi(true, gp(0), X17, 8, 8);
                self.a.untag(k);
            }
            Op::Sahf if self.flags_nzcv_on() => {
                // (OF kept when it is read: V of the carrier)
                let of = live & fl::OF != 0;
                if of {
                    let held = self.nz_cur;
                    self.carrier_out(held);
                    self.a.mrs_nzcv(X17);
                }
                let k = self.a.tag(cause::FLAGS);
                self.a.ubfx(false, T1, gp(0), 8, 8);
                self.nzcv_record(T1, of.then_some((X17, 28)));
                self.a.untag(k);
            }
            Op::Pushf if self.flags_nzcv_on() => {
                let held = self.nz_cur;
                self.carrier_out(held);
                self.carrier_save();
                let k = self.a.tag(cause::FLAGS);
                self.a.ldr_uoff(8, T0, ST, off::RFLAGS);
                self.a.mov_imm(true, T1, fl::ARITH);
                self.a.bic(true, T0, T0, T1);
                self.flags_from_carrier(X17, true);
                self.a.orr(true, T0, T0, X17);
                // (bit 1 reads as one, as CpuState::rflags gives it)
                self.a.orr_imm(true, T0, T0, 2);
                self.a.untag(k);
                // (the store first, then RSP, as PUSH)
                if self.cfg.push_index {
                    self.a.str_pre_sized(s, T0, RSP_, -(s as i32));
                } else {
                    self.a.stur(s, T0, RSP_, -(s as i32));
                    self.a.sub_imm(true, RSP_, RSP_, s as u32);
                }
            }
            // (TF set: the helper, which kicks the thread for the trap)
            Op::Popf if self.flags_nzcv_on() && !self.cfg.single_step => {
                self.a.ldur(s, T0, RSP_, 0);
                let slow = self.a.tbz_fwd(true, T0, 8);
                let k = self.a.tag(cause::FLAGS);
                self.a.add_imm(true, RSP_, RSP_, s as u32);
                let w = fl::ARITH | fl::DF | fl::TF | if s >= 4 { fl::AC | fl::ID } else { 0 };
                self.a.ldr_uoff(8, X16, ST, off::RFLAGS);
                self.a.mov_imm(true, X17, w);
                self.a.bic(true, X16, X16, X17);
                self.a.and(true, X17, T0, X17);
                self.a.orr(true, X16, X16, X17);
                self.a.str_uoff(8, X16, ST, off::RFLAGS);
                self.nzcv_record(T0, Some((T0, 11)));
                self.a.untag(k);
                let done = self.a.bcond_fwd(Cond::Al);
                let here = self.a.pos();
                self.a.fix_tbz(slow, here);
                self.helper_inst(addr, i);
                let here = self.a.pos();
                self.a.fix_bcond(done, here);
                self.known = None;
                self.nzcv_live_from = None;
                self.nzcv = None;
            }
            // SAHF: SF/ZF/AF/PF/CF from AH; OF kept (materialized first when it may be read)
            Op::Sahf if !self.cfg.interp_only => {
                // OF kept: only OF is computed (inline for the common producers), not every
                // flag (one program: 12 K materializations per run)
                let keep_of = live & fl::OF != 0;
                if keep_of {
                    let c = self.cond(0);
                    self.a.cset(false, T2, c);
                }
                self.a.ldr_uoff(8, X16, ST, off::RFLAGS);
                self.a.mov_imm(true, X17, fl::ARITH);
                self.a.bic(true, X16, X16, X17);
                if keep_of {
                    self.a.orr_lsl(true, X16, X16, T2, 11);
                }
                self.a.ubfx(true, X17, gp(0), 8, 8);
                self.a
                    .mov_imm(true, T0, fl::SF | fl::ZF | fl::AF | fl::PF | fl::CF);
                self.a.and(true, X17, X17, T0);
                self.a.orr(true, X16, X16, X17);
                self.a.str_uoff(8, X16, ST, off::RFLAGS);
                self.a.movz(true, FOP, MATERIALIZED as u32, 0);
                self.fop_stale = false;
                self.known = Some((MATERIALIZED, 0));
                self.nzcv = None;
            }
            // LAHF: AH = SF:ZF:0:AF:0:PF:1:CF (one game's i386 code: 17.6 M a run
            // through the helper, games-steam.md)
            Op::Lahf if !self.cfg.interp_only => self.lahf(),
            // XLAT: AL = [(E)BX + AL] (one game: 5 M a run)
            Op::Xlat if !self.cfg.interp_only => self.xlat(addr, i),
            Op::Rol | Op::Ror if live == 0 && s >= 4 && matches!(src, Operand::Imm(_)) => {
                let Operand::Imm(c) = src else { return };
                let bits = 8 * s as u32;
                let c = (c as u64 & if sf { 63 } else { 31 }) as u32 % bits;
                let a = self.read(&d, s, T0);
                let r = if i.op == Op::Ror {
                    c
                } else {
                    (bits - c) % bits
                };
                let rd = Self::dst_reg(&d).unwrap_or(T2);
                self.a.extr(sf, rd, a, a, r);
                if rd == T2 {
                    self.write(&d, s, T2);
                }
            }
            Op::Rol | Op::Ror if !i.lock => self.rotate(i, live),
            // RCL / RCR r/m32 (one benchmark: 0.10 M RCR r32 a minute through the
            // helper, x86-emulator.md 10.27)
            Op::Rcl | Op::Rcr if s == 4 && !i.lock && !self.cfg.interp_only => {
                self.rotate_cf(i, live)
            }
            Op::Shld | Op::Shrd if !self.shld(i, live) => self.helper_inst(addr, i),
            Op::Shld | Op::Shrd => {}
            Op::Cmov => {
                let c = self.cond(i.cc);
                let v = self.read(&src, s, T0);
                match d {
                    Operand::Gpr { num, size: 8 } => self.a.csel(true, gp(num), v, gp(num), c),
                    Operand::Gpr { num, size: 4 } => self.a.csel(false, gp(num), v, gp(num), c),
                    Operand::Gpr { num, .. } => {
                        self.a.csel(false, X16, v, gp(num), c);
                        self.a.bfi(true, gp(num), X16, 0, 16);
                    }
                    _ => {}
                }
            }
            // (Config::narrow_fast: a low byte cleared off the flags' path, then CINC)
            Op::Setcc if self.cfg.narrow_fast && matches!(d, Operand::Gpr { size: 1, .. }) => {
                let Operand::Gpr { num, .. } = d else {
                    unreachable!()
                };
                let c = self.cond(i.cc);
                let r = gp(num);
                let ok = self.a.and_imm(true, r, r, !0xff);
                debug_assert!(ok, "AND #~0xff is a logical immediate");
                self.a.cinc(true, r, r, c);
            }
            Op::Setcc => {
                let c = self.cond(i.cc);
                self.a.cset(false, X16, c);
                self.write(&d, 1, X16);
            }
            // a region's fork (Config::region_max): the path goes on; taken, the branch goes to
            // an out-of-line path of the region (patched where that path starts, which takes
            // this state) or out through its slot. NZCV still
            // holds the producer's flags after it when this one read them there.
            Op::Jcc
                if let Some(RgInst {
                    fork: Some(taken), ..
                }) = self.rg =>
            {
                let kept = self.nz_cur.filter(|&k| nz_map(k, i.cc >> 1).is_some());
                let exit_kept = self.exit_held().filter(|&k| nz_map(k, i.cc >> 1).is_some());
                let pend = self.f2.is_some();
                let c = self.cond(i.cc);
                if pend && self.f2.is_none() {
                    self.state_canon();
                }
                let exit_kept = exit_kept.filter(|_| !pend || self.f2_still_held());
                match taken {
                    Taken::Path(_) => self.rg_bc = Some(self.a.bcond_fwd(c)),
                    Taken::Exit => {
                        let p = self.a.bcond_fwd(c.invert());
                        let stale = self.fop_stale;
                        if self.f2_unit() && self.f2.is_some() {
                            let p2 = self.f2.take();
                            let was_ek = self.exit_known;
                            self.f2_exit(p2, i.target);
                            // Z2 / held2: share the plain Jcc taken-edge rule
                            // (`!had_exit_rec && (known || exit_known)`).
                            self.edge_held =
                                self.taken_edge_held(exit_kept, self.exit_rec.is_some());
                            self.slot(i.target);
                            self.edge_held = None;
                            self.exit_known = was_ek;
                            self.f2 = p2;
                            self.fop_stale = stale;
                            let t = self.a.pos();
                            self.a.fix_bcond(p, t);
                            if self.sm {
                                self.bounds.push((t as u32, addr));
                                self.note_state();
                            }
                        } else {
                            self.slot(i.target);
                            self.fop_stale = stale;
                            let t = self.a.pos();
                            self.a.fix_bcond(p, t);
                        }
                    }
                    Taken::Join(s) => self.unit_branch(Some(c), s, addr, kept.or(exit_kept)),
                }
                self.nzcv = kept;
            }
            // a unit's JMP to one of its own blocks: the segment's end branches (or falls in)
            Op::Jmp if self.rg.is_some_and(|r| r.goes_on) => {}
            // a Jcc the block goes on after (Config::nzcv_into_jcc): taken, it leaves through its
            // slot; NZCV still holds the producer's flags for the next Jcc when this one read
            // them there
            Op::Jcc
                if self.carrier
                    && self.entry_live
                    && self.cfg.nzcv_into_jcc
                    && !self.at_end(addr)
                    && i.target == self.start
                    && !self.cfg.single_step
                    && !self.jit.t2_head(self.start) =>
            {
                // NZCV-CARRIER: the back edge takes the carrier, the path that goes on its record
                // form (an entry that reads no flag: the arm below, the chain's record may be
                // elided); through Tr::loop_back, as the block-end self-loop
                let held = self.nz_cur;
                self.carrier_out(held);
                self.carrier_save();
                self.nz_cur = self.nzcv.take();
                let c = self.cond(i.cc);
                let to = self.loop_back();
                self.carrier_branch(c, (i.cc >> 1 == 5).then_some(FS2), to);
                self.nzcv = None;
            }
            Op::Jcc if self.cfg.nzcv_into_jcc && !self.at_end(addr) => {
                if let Some(fb) = self.fused_br.take() {
                    if i.target == self.start
                        && !self.cfg.single_step
                        && !self.jit.t2_head(self.start)
                    {
                        self.loops = true;
                        self.loop_head = Some(0);
                        if self.f2.is_some() && self.jit.live_in(self.start, 2) != 0 {
                            self.f2_canon();
                        } else if self.cfg.lazy_fault_flags
                            && let Some(p) = self.f2
                            && p.names_flag()
                        {
                            if !p.names(FOP) {
                                self.f2_drop(p);
                            } else {
                                let p2 = self.f2.take();
                                let stale = self.fop_stale;
                                let skip = fb.emit_fwd(&mut self.a, true);
                                self.f2_drop(p);
                                if self.sm {
                                    self.state_point();
                                }
                                let from = self.a.pos();
                                self.a.b(from, 0);
                                let t_cont = self.a.pos();
                                self.a.fix_any(skip, t_cont);
                                self.f2 = p2;
                                self.fop_stale = stale;
                                if self.sm && p2.is_some() {
                                    self.bounds.push((t_cont as u32, addr));
                                    self.note_state();
                                }
                                self.nzcv = None;
                                return;
                            }
                        }
                        self.fop_clear_if_dirty();
                        let from = self.a.pos();
                        if fb.reaches(from, 0) {
                            fb.emit_to(&mut self.a, false, from, 0);
                        } else {
                            let c = fb.materialize(&mut self.a);
                            let p = self.a.bcond_fwd(c);
                            self.a.fix_bcond(p, 0);
                        }
                    } else {
                        let p = fb.emit_fwd(&mut self.a, true);
                        let p2 = self.f2.take();
                        let stale = self.fop_stale;
                        self.f2_exit(p2, i.target);
                        self.slot(i.target);
                        self.f2 = p2;
                        self.fop_stale = stale;
                        let t = self.a.pos();
                        self.a.fix_any(p, t);
                        if (self.fallsb_fork || self.cfg.lazy_fault_flags)
                            && self.sm
                            && p2.is_some()
                        {
                            self.bounds.push((t as u32, addr));
                            self.note_state();
                        }
                    }
                    self.nzcv = None;
                    return;
                }
                if self.cfg.lazy_fault_flags
                    && self.f2.is_some_and(|p| p.is_imul())
                    && i.target == self.start
                    && !self.cfg.single_step
                    && !self.jit.t2_head(self.start)
                    && self.jit.live_in(self.start, 2) != 0
                {
                    self.f2_canon();
                    self.nz_cur = None;
                }
                let kept = self.nz_cur.filter(|&k| nz_map(k, i.cc >> 1).is_some());
                let c = self.cond(i.cc);
                if i.target == self.start && !self.cfg.single_step && !self.jit.t2_head(self.start)
                {
                    // a back edge to the entry (no loop head copies assumed): the block loops,
                    // so its drop kicks the threads running it (XS1)
                    self.loops = true;
                    self.loop_head = Some(0);
                    // (Config::flags2: a pending record written for the entry when it reads a
                    // flag; the next instructions then have it too)
                    if self.f2.is_some() && self.jit.live_in(self.start, 2) != 0 {
                        debug_assert!(
                            !self.f2.is_some_and(|p| p.is_imul()),
                            "FLAGS2: PEND_IMUL reached internal self-loop canon after cond()"
                        );
                        self.f2_canon();
                    } else if self.cfg.lazy_fault_flags
                        && let Some(p) = self.f2
                        && p.names_flag()
                    {
                        if !p.names(FOP) {
                            self.f2_drop(p);
                        } else {
                            let p2 = self.f2.take();
                            let stale = self.fop_stale;
                            let skip = self.a.bcond_fwd(c.invert());
                            self.f2_drop(p);
                            if self.sm {
                                self.state_point();
                            }
                            let from = self.a.pos();
                            self.a.b(from, 0);
                            let t_cont = self.a.pos();
                            self.a.fix_bcond(skip, t_cont);
                            self.f2 = p2;
                            self.fop_stale = stale;
                            if self.sm && p2.is_some() {
                                self.bounds.push((t_cont as u32, addr));
                                self.note_state();
                            }
                            self.nzcv = kept;
                            return;
                        }
                    }
                    if self.fop_stale && self.f2.is_some_and(|p| p.names(FOP)) {
                        let skip = self.a.bcond_fwd(c.invert());
                        self.fop_clear_if_dirty();
                        let from = self.a.pos();
                        self.a.b(from, 0);
                        let here = self.a.pos();
                        self.a.fix_bcond(skip, here);
                        self.fop_stale = true;
                    } else {
                        self.fop_clear_if_dirty();
                        let from = self.a.pos();
                        self.a.bcond(c, from, 0);
                    }
                } else {
                    let p = self.a.bcond_fwd(c.invert());
                    // (the record stays pending on the path that goes on)
                    let p2 = self.f2.take();
                    let stale = self.fop_stale;
                    self.f2_exit(p2, i.target);
                    self.edge_held = kept;
                    self.slot(i.target);
                    self.edge_held = None;
                    self.f2 = p2;
                    self.fop_stale = stale;
                    let t = self.a.pos();
                    self.a.fix_bcond(p, t);
                    // (Config::fallsb_f2: the path that goes on is under the Jcc's record again,
                    // past the state point its slot pushed, as LOOPSTEADY's exits are)
                    if (self.fallsb_fork || self.cfg.lazy_fault_flags) && self.sm && p2.is_some() {
                        self.bounds.push((t as u32, addr));
                        self.note_state();
                    }
                }
                self.nzcv = kept;
            }
            Op::Jcc | Op::Jmp if self.cfg.x87_zone_links && self.x87z => self.zone_branch(i, next),
            // Config::loop_steady: the back edge of a self-loop that may get a steady copy
            Op::Jcc if self.steady_jcc(addr, i) => self.steady_edge(addr, i, next),
            Op::Jcc
                if i.target == self.start
                    && !self.cfg.single_step
                    && !self.jit.t2_head(self.start) =>
            {
                if let Some(fb) = self.fused_br.take() {
                    if self.f2.is_some() && self.jit.live_in(self.start, 2) != 0 {
                        self.f2_canon();
                    } else if self.cfg.lazy_fault_flags
                        && let Some(p) = self.f2
                        && p.names_flag()
                    {
                        if !p.names(FOP) {
                            self.f2_drop(p);
                        } else if self.jit.live_in(next, 2) == 0 {
                            let _p2 = self.f2.take();
                            self.f2_drop(p);
                            if self.sm {
                                self.state_point();
                            }
                            let to = self.loop_back();
                            let from = self.a.pos();
                            if fb.reaches(from, to) {
                                fb.emit_to(&mut self.a, false, from, to);
                            } else {
                                let c = fb.materialize(&mut self.a);
                                let from = self.a.pos();
                                self.a.bcond(c, from, to);
                            }
                            self.exit_record();
                            self.slot(next);
                            return;
                        } else {
                            if self.yc.has_dirty() {
                                self.yflush();
                            }
                            if self.yc.has_mm_dirty() {
                                self.mflush();
                            }
                            let p2 = self.f2.take();
                            let stale = self.fop_stale;
                            let skip = fb.emit_fwd(&mut self.a, true);
                            self.f2_drop(p);
                            if self.sm {
                                self.state_point();
                            }
                            let to = self.loop_back_to();
                            self.loop_head = Some(to);
                            let from = self.a.pos();
                            self.a.b(from, to);
                            let t_fall = self.a.pos();
                            self.a.fix_any(skip, t_fall);
                            self.f2 = p2;
                            self.fop_stale = stale;
                            if self.sm && p2.is_some() {
                                self.bounds.push((t_fall as u32, addr));
                                self.note_state();
                            }
                            let p2 = self.f2.take();
                            self.exit_record();
                            self.f2_exit(p2, next);
                            self.slot(next);
                            return;
                        }
                    }
                    let p2 = self.f2.take();
                    self.fop_clear_if_dirty();
                    let to = self.loop_back();
                    let from = self.a.pos();
                    if fb.reaches(from, to) {
                        fb.emit_to(&mut self.a, false, from, to);
                    } else {
                        let c = fb.materialize(&mut self.a);
                        let p = self.a.bcond_fwd(c);
                        self.a.fix_bcond(p, to);
                    }
                    self.f2_exit(p2, next);
                    self.slot(next);
                    return;
                }
                // loop back-edge to this block's own entry: branch directly (at a head tier 2
                // can take a slot, so the first iteration's exit asks Jit::t2_wants for the loop:
                // Jit::t2_head)
                let lazy_back = self.cfg.carrier_edge_trim
                    && (self.yc_head.is_some() || self.warm_back())
                    && self.head_lazy_back
                    && self.cform.is_none()
                    && self.exit_rec.is_none();
                if self.carrier && self.entry_live && self.exit_rec.is_none() && !lazy_back {
                    // NZCV-CARRIER: both edges take the carrier, converted once (a head that
                    // reads no flag: the fall-through's slot converts on its own path)
                    let held = self.nz_cur;
                    self.carrier_out(held);
                    if self.yc_head.is_some() || self.warm_back() {
                        // (a loop head past the entry's save, the YMM one or the MMX warm
                        // one: the record form too)
                        self.carrier_save();
                        self.carried = true;
                    }
                    self.carrier_cond_prep(i.cc);
                    let c = self.cond(i.cc);
                    let to = self.loop_back();
                    self.carrier_branch(c, self.nz_back, to);
                    self.slot(next);
                    self.nz_back = None;
                    self.known = None;
                    return;
                }
                if self.cfg.lazy_fault_flags
                    && self.f2.is_some_and(|p| p.is_imul())
                    && (lazy_back || self.jit.live_in(self.start, 2) != 0)
                {
                    self.f2_canon();
                    self.nz_cur = None;
                }
                // (NZCV-CARRIER: before cond() consumes nz_cur; INC/DEC's exit_record may write NZCV)
                let held = self.exit_held().filter(|&k| nz_map(k, i.cc >> 1).is_some());
                let fall_held = if self
                    .exit_rec
                    .as_ref()
                    .is_some_and(|e| matches!(e.0.op, Op::Inc | Op::Dec))
                {
                    None
                } else {
                    held
                };
                let pend = self.f2.is_some();
                let c = self.cond(i.cc);
                // (a pending producer's condition may have compared its values again)
                let held = held.filter(|_| !pend || self.f2_still_held());
                let fall_held = fall_held.filter(|_| held.is_some());
                let nz_before = self.a.code.len();
                // (Config::flags2: a pending record written for the loop head when it reads a
                // flag, else on the exit alone; under lazy_back the head's suspend and fault
                // paths read the lazy record too, so flush f2 before the back edge)
                if self.f2.is_some() && (lazy_back || self.jit.live_in(self.start, 2) != 0) {
                    debug_assert!(
                        !self.f2.is_some_and(|p| p.is_imul()),
                        "FLAGS2: PEND_IMUL reached block-end self-loop canon after cond()"
                    );
                    self.f2_canon();
                } else if self.cfg.lazy_fault_flags
                    && let Some(p) = self.f2
                    && p.names_flag()
                {
                    if !p.names(FOP) {
                        self.f2_drop(p);
                    } else if self.jit.live_in(next, 2) == 0 {
                        let _p2 = self.f2.take();
                        self.f2_drop(p);
                        if self.sm {
                            self.state_point();
                        }
                        let to = self.loop_back();
                        let from = self.a.pos();
                        self.a.bcond(c, from, to);
                        self.exit_record();
                        self.edge_held = fall_held;
                        self.slot(next);
                        self.edge_held = None;
                        return;
                    } else {
                        if self.yc.has_dirty() {
                            self.yflush();
                        }
                        if self.yc.has_mm_dirty() {
                            self.mflush();
                        }
                        let p2 = self.f2.take();
                        let stale = self.fop_stale;
                        let skip = self.a.bcond_fwd(c.invert());
                        self.f2_drop(p);
                        if self.sm {
                            self.state_point();
                        }
                        let to = self.loop_back_to();
                        self.loop_head = Some(to);
                        let from = self.a.pos();
                        self.a.b(from, to);
                        let t_fall = self.a.pos();
                        self.a.fix_bcond(skip, t_fall);
                        self.f2 = p2;
                        self.fop_stale = stale;
                        if self.sm && p2.is_some() {
                            self.bounds.push((t_fall as u32, addr));
                            self.note_state();
                        }
                        let p2 = self.f2.take();
                        self.exit_record();
                        self.f2_exit(p2, next);
                        self.edge_held = fall_held;
                        self.slot(next);
                        self.edge_held = None;
                        return;
                    }
                }
                let mut p2 = self.f2.take();
                let to = self.loop_back();
                // (row 710 M1: held only when f2_nz_holds confirms f2_canon/loop_back wrote no
                // NZCV and a record is present for the fall-through edge)
                let fall_held = fall_held.filter(|_| self.f2_nz_holds(nz_before));
                if self.fop_stale
                    && p2.is_some_and(|p| p.names(FOP))
                    && self.jit.live_in(next, 2) != 0
                {
                    let skip = self.a.bcond_fwd(c.invert());
                    self.fop_clear_if_dirty();
                    let from = self.a.pos();
                    self.a.b(from, to);
                    let here = self.a.pos();
                    self.a.fix_bcond(skip, here);
                    self.fop_stale = true;
                } else {
                    if self.fop_stale && self.jit.live_in(next, 2) == 0 {
                        p2 = None;
                    }
                    self.fop_clear_if_dirty();
                    let from = self.a.pos();
                    self.a.bcond(c, from, to);
                }
                self.exit_record();
                self.f2_exit(p2, next);
                self.edge_held =
                    fall_held.filter(|_| self.known.is_some() || self.exit_known.is_some());
                self.slot(next);
                self.edge_held = None;
            }
            Op::Jcc
                if self.carrier
                    && self.exit_rec.is_none()
                    && self.jit.live_in(next, 2) != 0
                    && self.jit.live_in(i.target, 2) != 0 =>
            {
                // NZCV-CARRIER: both edges take the carrier, converted once before the B.cond
                // (which reads it: a SUB-form NZCV), so Jit::link can still point the B.cond
                // straight at its target
                let held = self.nz_cur;
                self.carrier_out(held);
                self.carrier_cond_prep(i.cc);
                let c = self.cond(i.cc);
                let p = self.a.bcond_fwd(c);
                self.slot(next);
                let t = self.a.pos();
                self.a.fix_bcond(p, t);
                self.slot_bcond(i.target, p);
                self.nz_back = None;
                self.known = None;
            }
            Op::Jcc => {
                if self.cfg.lazy_fault_flags
                    && self.f2.is_some_and(|p| p.is_imul())
                    && self.jcc_fall_live(addr, next)
                    && self.jcc_taken_live(addr, i.target)
                {
                    self.f2_canon();
                    self.nz_cur = None;
                }
                if let Some(fb) = self.fused_br.take() {
                    if self.f2.is_none() {
                        let p = fb.emit_fwd(&mut self.a, false);
                        self.slot(next);
                        let t = self.a.pos();
                        self.a.fix_any(p, t);
                        self.slot(i.target);
                        return;
                    }
                    let p2 = if self.cfg.jcc_sink && !self.carrier {
                        let fall_live = self.jcc_fall_live(addr, next);
                        let taken_live = self.jcc_taken_live(addr, i.target);
                        if fall_live && taken_live {
                            self.f2_canon();
                            self.state_canon();
                            None
                        } else {
                            let p_rec = self.f2.take().expect("f2 checked non-none");
                            if !fall_live && !taken_live {
                                debug_assert!(!p_rec.names(FOP) || self.fop_stale);
                                self.fop_clear_if_dirty();
                                if self.sm {
                                    self.state_point();
                                }
                                let p = fb.emit_fwd(&mut self.a, false);
                                self.slot(next);
                                let t = self.a.pos();
                                self.a.fix_any(p, t);
                                self.slot(i.target);
                                return;
                            }
                            if fall_live {
                                let stale = self.fop_stale;
                                let p = fb.emit_fwd(&mut self.a, true);
                                debug_assert!(!p_rec.names(FOP) || self.fop_stale);
                                self.f2_drop(p_rec);
                                self.fop_clear_if_dirty();
                                self.slot(i.target);
                                let t = self.a.pos();
                                self.a.fix_any(p, t);
                                self.fop_stale = stale;
                                if self.sm {
                                    self.f2 = Some(p_rec);
                                    self.bounds.push((t as u32, addr));
                                    self.note_state();
                                    self.f2 = None;
                                }
                                self.f2_emit(p_rec);
                                self.exit_known = Some(p_rec.emitted_known());
                                self.slot(next);
                                return;
                            }
                            let stale = self.fop_stale;
                            let p = fb.emit_fwd(&mut self.a, false);
                            debug_assert!(!p_rec.names(FOP) || self.fop_stale);
                            self.f2_drop(p_rec);
                            self.fop_clear_if_dirty();
                            self.slot(next);
                            let t = self.a.pos();
                            self.a.fix_any(p, t);
                            self.fop_stale = stale;
                            if self.sm {
                                self.f2 = Some(p_rec);
                                self.bounds.push((t as u32, addr));
                                self.note_state();
                                self.f2 = None;
                            }
                            self.f2_emit(p_rec);
                            self.exit_known = Some(p_rec.emitted_known());
                            self.slot(i.target);
                            return;
                        }
                    } else {
                        let p2 = self.f2_split(next, i.target);
                        if p2.is_none() {
                            self.state_canon();
                        }
                        p2
                    };
                    let stale = self.fop_stale;
                    let p = fb.emit_fwd(&mut self.a, false);
                    self.f2_exit(p2, next);
                    self.slot(next);
                    let t = self.a.pos();
                    self.a.fix_any(p, t);
                    self.fop_stale = stale;
                    if self.sm && p2.is_some() {
                        self.f2 = p2;
                        self.bounds.push((t as u32, addr));
                        self.note_state();
                        self.f2 = None;
                    }
                    self.f2_exit(p2, i.target);
                    self.slot(i.target);
                    return;
                }
                // (NZCV-CARRIER: the producer whose flags host NZCV holds, taken before cond()
                // consumes nz_cur: a known record's, or a pending FLAGS2 one's while its
                // flag-setting form still stands after the condition)
                let kept = self.exit_held().filter(|&k| nz_map(k, i.cc >> 1).is_some());
                let pend = self.f2.is_some();
                let c = self.cond(i.cc);
                let kept = kept.filter(|_| !pend || self.f2_still_held());
                // (Config::flags2: a pending record on each exit whose target reads a flag)
                let mut p2 = if self.cfg.jcc_sink && !self.carrier {
                    if let Some(p_rec) = self.f2 {
                        let fall_live = self.jcc_fall_live(addr, next);
                        let taken_live = self.jcc_taken_live(addr, i.target);
                        if fall_live && taken_live {
                            debug_assert!(
                                !p_rec.is_imul(),
                                "FLAGS2: PEND_IMUL reached jcc_sink both-live canon after cond()"
                            );
                            self.f2_canon();
                            if pend {
                                self.state_canon();
                            }
                            None
                        } else {
                            let p_rec = self.f2.take().expect("f2 checked Some");
                            let p2 = Some(p_rec);
                            if !fall_live && !taken_live {
                                // (both edges dead: canonicalise before B.cond so statemap::check
                                // sees no branch past a state point and bcond_retarget stays
                                // active)
                                debug_assert!(!p_rec.names(FOP) || self.fop_stale);
                                self.fop_clear_if_dirty();
                                if self.sm {
                                    self.state_point();
                                }
                                let p = self.a.bcond_fwd(c);
                                self.exit_record();
                                self.slot(next);
                                let t = self.a.pos();
                                self.a.fix_bcond(p, t);
                                self.slot(i.target);
                                return;
                            }
                            if fall_live {
                                // (Layout (b) inverted: taken falls into its slot without paying
                                // the record or an extra B.al; fall-through takes the pending
                                // bound)
                                let stale = self.fop_stale;
                                let p = self.a.bcond_fwd(c.invert());
                                self.jcc_sink_dead(p2);
                                self.slot(i.target);
                                let t = self.a.pos();
                                self.a.fix_bcond(p, t);
                                self.fop_stale = stale;
                                if self.sm {
                                    self.f2 = p2;
                                    self.bounds.push((t as u32, addr));
                                    self.note_state();
                                    self.f2 = None;
                                }
                                self.exit_record();
                                self.f2_emit(p_rec);
                                self.exit_known = Some(p_rec.emitted_known());
                                self.slot(next);
                                return;
                            }
                            // (Layout (a): fall-through dead, taken takes the pending bound +
                            // f2_emit)
                            let stale = self.fop_stale;
                            let p = self.a.bcond_fwd(c);
                            self.exit_record();
                            self.jcc_sink_dead(p2);
                            self.slot(next);
                            let t = self.a.pos();
                            self.a.fix_bcond(p, t);
                            self.fop_stale = stale;
                            if self.sm {
                                self.f2 = p2;
                                self.bounds.push((t as u32, addr));
                                self.note_state();
                                self.f2 = None;
                            }
                            self.f2_emit(p_rec);
                            self.exit_known = Some(p_rec.emitted_known());
                            self.slot(i.target);
                            return;
                        }
                    } else {
                        if pend {
                            // (cond() canonicalised the record before B.cond)
                            self.state_canon();
                        }
                        None
                    }
                } else {
                    let p2 = self.f2_split(next, i.target);
                    if self.cfg.lazy_fault_flags && pend && p2.is_none() {
                        self.state_canon();
                    }
                    p2
                };
                let had_exit_rec = self.exit_rec.is_some();
                // (NZCV-CARRIER: only INC/DEC's exit record writes NZCV, its CF save; CMP, TEST
                // and SUB's leave it alone, as in carrier_out)
                let fall_held = kept.filter(|_| {
                    !self
                        .exit_rec
                        .as_ref()
                        .is_some_and(|e| matches!(e.0.op, Op::Inc | Op::Dec))
                });
                if p2.is_some() && self.jit.live_in(next, 2) != 0 {
                    // (on the fall-through alone: the taken exit keeps the B.cond two words
                    // before its slot, which Jit::link points straight at the target)
                    let stale = self.fop_stale;
                    let p = self.a.bcond_fwd(c);
                    let f = self.a.bcond_fwd(Cond::Al);
                    let t = self.a.pos();
                    self.a.fix_bcond(p, t);
                    if self.cfg.lazy_fault_flags {
                        self.f2_exit(p2, i.target);
                    }
                    self.edge_held = self.taken_edge_held(kept, had_exit_rec);
                    self.slot_bcond(i.target, p);
                    self.edge_held = None;
                    let t = self.a.pos();
                    self.a.fix_bcond(f, t);
                    self.fop_stale = stale;
                    if self.cfg.lazy_fault_flags && self.sm {
                        self.f2 = p2;
                        self.bounds.push((t as u32, addr));
                        self.note_state();
                        self.f2 = None;
                    }
                    self.exit_record();
                    self.f2_exit(p2, next);
                    self.edge_held =
                        fall_held.filter(|_| self.known.is_some() || self.exit_known.is_some());
                    self.slot(next);
                    self.edge_held = None;
                    return;
                }
                if self.fop_stale
                    && self.exit_rec.is_none()
                    && (p2.is_none()
                        || (self.jit.live_in(next, 2) == 0 && self.jit.live_in(i.target, 2) == 0))
                {
                    p2 = None;
                    self.fop_clear_if_dirty();
                }
                let stale = self.fop_stale;
                let p = self.a.bcond_fwd(c);
                self.exit_record();
                self.f2_exit(p2, next);
                self.edge_held =
                    fall_held.filter(|_| self.known.is_some() || self.exit_known.is_some());
                self.slot(next);
                self.edge_held = None;
                let t = self.a.pos();
                self.a.fix_bcond(p, t);
                self.fop_stale = stale;
                if self.cfg.lazy_fault_flags && self.sm && p2.is_some() {
                    self.f2 = p2;
                    self.bounds.push((t as u32, addr));
                    self.note_state();
                    self.f2 = None;
                }
                self.f2_exit(p2, i.target);
                self.edge_held = self.taken_edge_held(kept, had_exit_rec);
                self.slot_bcond(i.target, p);
                self.edge_held = None;
            }
            Op::Jmp
                if i.target == self.start
                    && !self.cfg.single_step
                    && !self.jit.t2_head(self.start) =>
            {
                if self.carrier && (live != 0 || self.entry_live) {
                    let lazy_back = self.cfg.carrier_edge_trim
                        && (self.yc_head.is_some() || self.warm_back())
                        && self.head_lazy_back
                        && self.cform.is_none()
                        && self.exit_rec.is_none();
                    if lazy_back {
                        if self.f2.is_some() {
                            self.f2_canon();
                        }
                    } else {
                        self.carrier_out(None);
                        if self.yc_head.is_some() || self.warm_back() {
                            // (a loop head past the entry's save, the YMM one or the MMX warm
                            // one: the record form too)
                            self.carrier_save();
                        }
                    }
                }
                let p2 = self.f2.take();
                self.f2_exit(p2, self.start);
                let to = self.loop_back();
                let from = self.a.pos();
                self.a.b(from, to);
            }
            Op::Jmp if self.cfg.inline_ec && self.jit.is_native(i.target) => {
                self.state_canon();
                if self.carrier {
                    // (ec_call takes the carrier: an edge)
                    self.carrier_out(None);
                }
                self.note_ec(i.target);
                self.guest_imm(X16, i.target);
                self.b_to(self.stubs.ec_call);
            }
            Op::Jmp => {
                let p2 = self.f2.take();
                self.f2_exit(p2, i.target);
                self.slot(i.target);
            }
            // Config::call_inline: the callee follows; the CALL is its push (first: the decode
            // decided it, whatever is_native answers now)
            Op::Call if self.inl == Inl::Call => {
                self.ret_addr(next);
                self.push_return(s);
            }
            Op::Call if self.cfg.inline_ec && self.jit.is_native(i.target) => {
                // call into ARM64EC code: push the return address, enter it inline
                self.state_canon();
                self.note_ec(i.target);
                self.ret_addr(next);
                self.a.stur(8, T0, RSP_, -8);
                self.a.sub_imm(true, RSP_, RSP_, 8);
                if self.carrier {
                    self.carrier_out(None);
                }
                self.guest_imm(X16, i.target);
                if self.x64_heap_on()
                    && let Some(site) = self.x64_heap_target(i.target)
                {
                    self.x64_heap_site(site, next, 8);
                }
                self.b_to(self.stubs.ec_call);
                self.known = None;
            }
            // single-step blocks: every transfer is a plain dispatch exit (nothing predicted,
            // nothing entered directly: the instruction is the whole step)
            Op::Call if self.cfg.single_step => {
                self.ret_addr(next);
                self.push_return(s);
                self.slot(i.target);
            }
            Op::CallInd if self.cfg.single_step => {
                let v = self.read(&d, s, T0);
                self.a.mov(true, X16, v);
                self.ret_addr(next);
                self.push_return(s);
                self.dispatch_exit();
            }
            Op::JmpInd if self.cfg.single_step => {
                let v = self.read(&d, s, T0);
                self.a.mov(true, X16, v);
                self.dispatch_exit();
            }
            Op::Ret if self.cfg.single_step => {
                let n = if let Operand::Imm(n) = d { n as u64 } else { 0 } + s as u64;
                self.a.ldur(s, X16, RSP_, 0);
                if n < 4096 {
                    self.a.add_imm(true, RSP_, RSP_, n as u32);
                } else {
                    self.a.mov_imm(true, X17, n);
                    self.a.add(true, RSP_, RSP_, X17);
                }
                self.dispatch_exit();
            }
            // near branches: `s` = 8, or 4 in 32-bit mode (32-bit return addresses and targets)
            Op::Call if self.cfg.call_next && i.target == next => {
                // `call $+5`: the return address is pushed and nothing returns to it (it is
                // popped): no ring entry, which would leave the ring one entry off for every
                // return above it, and no BL, which would do the same to the host's return stack
                self.ret_addr(next);
                self.push_return(s);
                if self.at_end(addr) && !self.rg.is_some_and(|r| r.goes_on) {
                    self.slot(next);
                }
            }
            Op::Call => {
                self.ret_addr(next);
                self.push_return(s);
                // (I386-FSCOPE: a record still pending here, kept through the push, is dead when
                // the callee writes every flag before it reads one or may fault, and is written
                // otherwise)
                let pend = self.f2.is_some();
                let reads = (self.carrier || pend) && self.jit.live_in(i.target, 2) != 0;
                if pend && !reads {
                    if let Some(p) = self.f2.take() {
                        self.f2_drop(p);
                    }
                    self.state_canon();
                } else if pend && !self.carrier {
                    self.state_canon();
                }
                if self.carrier && reads {
                    // (before the ring push: its continuation address counts the words to the BL)
                    self.state_canon();
                    self.carrier_out(None);
                }
                // (before the ring push: clear stale FOP here so call_slot's state_canon never
                // inserts a word between ring_push and the BL)
                self.fop_clear_if_dirty();
                self.ring_push(0);
                self.call_slot(i.target);
                self.call_return(addr, next);
            }
            // Config::ic_callinl: guarded monomorphic-IC leaf inline. Push the
            // return address first (exact [ESP] for stack-arg reads and mid-leaf faults),
            // canonicalize state, place flags into both the carrier (for the miss path) and the
            // canonical record form (for the inlined leaf hit path), and guard X16 == target
            // without touching NZCV, FOP/FRES/FS1/FS2, or X16.
            Op::CallInd if matches!(self.inl, Inl::CallInd(_, _)) => {
                let Inl::CallInd(target, deopt_slot) = self.inl else {
                    unreachable!()
                };
                let v = self.read(&d, s, T0);
                self.a.mov(true, X16, v);
                #[cfg(debug_assertions)]
                let w_after_mov = self.a.code.len();
                self.ret_addr(next);
                self.push_return(s);
                #[cfg(debug_assertions)]
                let w_after_push = self.a.code.len();
                self.state_canon();
                let carry_flags = self.carrier
                    && (live != 0
                        || self.cfg.bits32
                        || self.cfg.x64_flags_calls
                        || self.carried
                        || self.cform.is_some()
                        || self.exit_rec.is_some());
                if carry_flags {
                    if !self.carried || self.cform.is_some() || self.exit_rec.is_some() {
                        self.carrier_out(None);
                    }
                    self.carrier_save();
                }
                let flags_dead = self.flags_dead_in
                    && !self.cfg.bits32
                    && !self.cfg.x64_flags_calls
                    && !carry_flags
                    && self.known.is_none()
                    && !self.carried;
                #[cfg(debug_assertions)]
                {
                    let w_before_guard = self.a.code.len();
                    debug_assert_eq!(
                        check_preserved_err(
                            &self.a.code[w_after_mov..w_after_push],
                            w_after_mov * 4,
                            &self.relocs,
                            &[X16, T1, RING],
                            false,
                            None,
                        ),
                        Ok(()),
                        "J4: word in ret_addr/push_return clobbered X16/T1/RING or called a helper"
                    );
                    debug_assert_eq!(
                        check_preserved_err(
                            &self.a.code[w_after_push..w_before_guard],
                            w_after_push * 4,
                            &self.relocs,
                            &[X16, T0, T1, RING],
                            true,
                            Some(self.stubs.carrier_dyn),
                        ),
                        Ok(()),
                        "J4: word between push_return and guard clobbered X16/T0/T1/RING or called an unbracketed helper"
                    );
                }
                let k = self.a.tag(cause::INDIRECT);
                self.guest_imm(X17, target);
                self.a.eor(true, X17, X17, X16);
                let miss = self.a.cbz_fwd(true, true, X17);
                let hit_decay = deopt_slot.map(|slot| {
                    // 3-word exact per-slot thread-local check (4096 bits = 512 B in
                    // `JitThread::ic_miss`, zero aliasing): monomorphic threads keep their slot
                    // bit 0 so `tbnz` is never taken and hits never touch shared `data::IC_DEOPT`.
                    self.a.ldr_uoff(8, X17, a64::SP, super::FRAME_IC_MISS);
                    self.a.ldr_uoff(4, X17, X17, 4 * (slot >> 5));
                    let br = self.a.tbz_fwd(true, X17, slot & 31);
                    let back = self.a.pos();
                    (br, back)
                });
                self.a.untag(k);
                self.ic_inl_miss.push(IcInlMiss {
                    miss,
                    next,
                    join: 0,
                    deopt_slot,
                    hit_decay,
                    flags_dead,
                });
                self.nopic = true;
            }
            Op::CallInd if self.cfg.ic_calls && self.cfg.link && ic_site(&d) => {
                let heap = self.x64_heap_kind(&d);
                let v = self.read(&d, s, T0);
                self.a.mov(true, X16, v);
                self.ret_addr(next);
                self.push_return(s);
                // the inline cache (jit/ic.rs): a hit calls the translation with a BL, the
                // ring's continuation the word after it; the miss path is at the block's end
                self.state_canon();
                if self.carrier && (live != 0 || self.cfg.bits32 || self.cfg.x64_flags_calls) {
                    // (NZCV-CARRIER: an edge to the callee, which reads the flags when they
                    // cross calls; under call_cont `live` is what the code after the call reads,
                    // the callee's flags, so it can be 0 while the callee reads ours)
                    self.carrier_out(None);
                }
                if let Some(site) = heap {
                    self.x64_heap_site(site, next, s);
                }
                let (ldr, miss) = self.ic_check();
                self.ring_push(0);
                let slot = self.ic_slot(true);
                let join = self.a.pos();
                self.ics.push(IcSite {
                    ldr,
                    miss,
                    slot,
                    join: Some(join),
                });
                self.call_return(addr, next);
            }
            Op::JmpInd if self.cfg.ic_jumps && self.cfg.link && ic_site(&d) => {
                let v = self.read(&d, s, T0);
                self.a.mov(true, X16, v);
                self.state_canon();
                if self.carrier && live != 0 {
                    self.carrier_out(None);
                }
                let (ldr, miss) = self.ic_check();
                let slot = self.ic_slot(false);
                self.ics.push(IcSite {
                    ldr,
                    miss,
                    slot,
                    join: None,
                });
            }
            Op::CallInd => {
                let heap = self.x64_heap_kind(&d);
                let v = self.read(&d, s, T0);
                self.a.mov(true, X16, v);
                self.ret_addr(next);
                self.push_return(s);
                // the table lookup inline: each call site gets its own BLR, which the
                // host predicts per site; through the shared stub's one BR every indirect call
                // (SQLite's IAT calls to malloc, memcpy...) competed for one prediction
                self.state_canon();
                if self.carrier && (live != 0 || self.cfg.bits32 || self.cfg.x64_flags_calls) {
                    // (the callee reads the flags when they cross calls, as above)
                    self.carrier_out(None);
                }
                if let Some(site) = heap {
                    self.x64_heap_site(site, next, s);
                }
                self.ring_push(self.probe_words());
                let miss = self.table_probe();
                let k = self.a.tag(cause::INDIRECT);
                self.a.blr(T1);
                self.a.untag(k);
                let join = self.a.pos();
                self.ind_miss.push((miss, join));
                self.call_return(addr, next);
            }
            Op::JmpInd => {
                let v = self.read(&d, s, T0);
                self.a.mov(true, X16, v);
                self.state_canon();
                if self.carrier && live != 0 {
                    self.carrier_out(None);
                }
                let miss = self.table_probe();
                let k = self.a.tag(cause::INDIRECT);
                self.a.br(T1);
                let here = self.a.pos();
                self.a.fix_bcond(miss, here);
                self.b_to(self.stubs.indirect);
                self.a.untag(k);
            }
            // Config::call_inline (and call_inline_unit): an inlined callee's RET goes on at the
            // code after its CALL when it pops that CALL's return address, else leaves as a ring
            // miss does (x16 the popped address). The guard is EOR + CBNZ, which leaves NZCV
            // alone (for flags in NZCV across edges).
            Op::Ret if matches!(self.inl, Inl::Ret(_)) => {
                let Inl::Ret(back) = self.inl else {
                    unreachable!()
                };
                self.ret_pop(d, s);
                // (I386-FSCOPE: a record kept pending through the pop stays pending on the path
                // that goes on, and the guard's miss writes it, Tr::finish; dirty upper halves
                // make the state canonical here, the record with them)
                if self.f2.is_some() && (self.yc.has_dirty() || self.yc.has_mm_dirty()) {
                    self.f2_canon();
                }
                if let Some(p) = self.f2 {
                    let k = self.a.tag(cause::RET_CHECK);
                    self.guest_imm(T0, back);
                    if self.carrier {
                        self.a.eor(true, T0, T0, X16);
                    } else {
                        self.a.eor_lsr(true, T0, T0, X16, 0);
                    }
                    let miss = self.a.cbz_fwd(true, true, T0);
                    self.inl_miss.push((miss, Some(p), None));
                    self.a.untag(k);
                    if !self.carrier {
                        self.nzcv = None;
                    }
                    return;
                }
                self.state_canon();
                if self.carrier {
                    // NZCV-CARRIER (contract §7): the guard's miss is an edge (the indirect stub):
                    // with the flags live there (they cross returns) the carrier, and its record
                    // form for the path that goes on; the guard leaves NZCV and x16 alone.
                    // OPT-X64 CARRIER_EDGE_TRIM: on the hot (predicted) path the record stays as
                    // it is; only the cold `inl_miss` tail converts it to the carrier.
                    let cold_carrier = if self.cfg.bits32 || self.cfg.x64_flags_calls {
                        debug_assert!(self.cform.is_none(), "state_canon clears cform");
                        if self.cfg.carrier_edge_trim && self.exit_rec.is_none() && !self.carried {
                            Some(self.known)
                        } else {
                            self.carrier_out(None);
                            self.carrier_save();
                            None
                        }
                    } else {
                        None
                    };
                    let k = self.a.tag(cause::RET_CHECK);
                    self.guest_imm(T0, back);
                    self.a.eor(true, T0, T0, X16);
                    let miss = self.a.cbz_fwd(true, true, T0);
                    self.inl_miss.push((miss, None, cold_carrier));
                    self.a.untag(k);
                    return;
                }
                let k = self.a.tag(cause::RET_CHECK);
                self.guest_imm(T0, back);
                self.a.eor_lsr(true, T0, T0, X16, 0);
                let miss = self.a.cbz_fwd(true, true, T0);
                self.inl_miss.push((miss, None, None));
                self.a.untag(k);
                self.nzcv = None;
            }
            // Config::ic_callinl: inlined leaf's RET under a guarded CallInd.
            // Falls through to `join` (where the target-mismatch miss path also rejoins with
            // canonical lazy flags in FOP/FRES/FS1/FS2). Under NZCV-CARRIER, converts into the
            // carrier (for the RET-guard miss edge) and saves the canonical record form (for the
            // join fall-through) before the EOR + CBNZ guard, matching `Inl::Ret`.
            Op::Ret if matches!(self.inl, Inl::RetInd(_)) => {
                let Inl::RetInd(back) = self.inl else {
                    unreachable!()
                };
                self.ret_pop(d, s);
                self.state_canon();
                if self.carrier
                    && (live != 0
                        || self.cfg.bits32
                        || self.cfg.x64_flags_calls
                        || self.carried
                        || self.cform.is_some()
                        || self.exit_rec.is_some())
                {
                    if !self.carried || self.cform.is_some() || self.exit_rec.is_some() {
                        self.carrier_out(None);
                    }
                    self.carrier_save();
                }
                let k = self.a.tag(cause::RET_CHECK);
                self.guest_imm(T0, back);
                if self.carrier {
                    self.a.eor(true, T0, T0, X16);
                } else {
                    self.a.eor_lsr(true, T0, T0, X16, 0);
                }
                let miss = self.a.cbz_fwd(true, true, T0);
                self.inl_miss.push((miss, None, None));
                self.a.untag(k);
                let join = self.a.pos();
                if let Some(m) = self.ic_inl_miss.last_mut() {
                    debug_assert_eq!(m.join, 0);
                    m.join = join;
                }
                self.known = None;
                self.hi_zero = 0;
                self.nzcv = None;
                self.nz_cur = None;
                self.f2 = None;
                self.cform = None;
                self.exit_rec = None;
                self.carried = false;
                self.yc.forget();
                if self.cfg.ywb {
                    self.ywb_called_out();
                }
                if self.mmxr_on() {
                    self.mmxr_called_out();
                }
            }
            Op::Ret => {
                self.ret_pop(d, s);
                // `Config::ret_hoist`: hoist `ring_pop` (`ldp x9, x10, [x24], #16`)
                // right after `ret_pop` (the only faulting access) and before `state_canon` and
                // inline `carrier_out`, so the ring load overlaps flag materialization. Only hoist
                // when `carrier_out` emits no helper call and `exit_rec` is None (`exit_record`
                // clobbers T0/T1; `carrier_known`, `carrier_pending`, `cform_out` and `state_canon`
                // never write T0/T1/RING/X16, and `ring_pop` never writes NZCV).
                let will_carrier = self.carrier && live != 0;
                let carrier_inline = !will_carrier
                    || (self.exit_rec.is_none()
                        && (self.cform.is_some()
                            || self
                                .f2
                                .is_some_and(|p| carrier_known_handles(Some((p.kind, p.size))))
                            || carrier_known_handles(self.known)));
                let hoist = self.cfg.ret_hoist && carrier_inline;
                #[cfg(debug_assertions)]
                let mut w_after_hoist = 0usize;
                if hoist {
                    let k = self.a.tag(cause::RET_CHECK);
                    self.ring_pop();
                    self.a.untag(k);
                    #[cfg(debug_assertions)]
                    {
                        w_after_hoist = self.a.code.len();
                    }
                }
                // (CARRIER_REC: a pending or kept carrier form goes to the carrier before the
                // state is made canonical, which would write its record: carried.rs)
                let early = will_carrier
                    && self.cfg.carrier_rec
                    && (self.f2.is_some() || self.cform.is_some());
                if early {
                    let held = self.nz_cur;
                    self.carrier_out(held);
                }
                // predicted return: pop the ring; on a match RET to the host continuation
                self.state_canon();
                if will_carrier && !early {
                    // (the pop, a pending record's words and the upper halves' stores leave NZCV
                    // as the last producer left it)
                    let held = self.nz_cur;
                    let start = self.bounds[self.insn_bound].0 as usize / 4;
                    debug_assert!(
                        held.is_none()
                            || self.a.code[start..]
                                .iter()
                                .all(|&w| !flags2::nzcv_writer(w)),
                        "NZCV-CARRIER: a word before the RET's carrier writes NZCV"
                    );
                    self.carrier_out(held);
                }
                let k = self.a.tag(cause::RET_CHECK);
                if hoist {
                    #[cfg(debug_assertions)]
                    debug_assert_eq!(
                        check_preserved_err(
                            &self.a.code[w_after_hoist..],
                            w_after_hoist * 4,
                            &self.relocs,
                            &[X16, T0, T1, RING],
                            false,
                            None,
                        ),
                        Ok(()),
                        "J2a: word between hoisted ring_pop and ret compare clobbered X16/T0/T1/RING or called a helper"
                    );
                } else {
                    self.ring_pop();
                }
                let miss = if self.carrier {
                    self.a.eor(true, X17, T0, X16);
                    self.a.cbz_fwd(true, true, X17)
                } else {
                    self.a.cmp(true, T0, X16);
                    self.a.bcond_fwd(Cond::Ne)
                };
                self.a.ret_reg(T1);
                let m = self.a.pos();
                self.a.fix_bcond(miss, m);
                self.b_to(self.stubs.indirect);
                self.a.untag(k);
            }
            Op::Loop | Op::Loope | Op::Loopne | Op::Jrcxz => {
                let sf = s == 8;
                let c = match i.op {
                    Op::Loope => Some(self.cond(4)),
                    Op::Loopne => Some(self.cond(5)),
                    _ => None,
                };
                // Clear stale FOP once before branching so both `next` and `i.target` see a
                // valid FOP (1 word on dirty path, 0 on clean; `movz` preserves NZCV).
                self.fop_clear_if_dirty();
                // the count is RCX or ECX, or CX in 32-bit code with the address-size prefix:
                // then tested in x16 and written back under ECX's upper half
                let ok = s != 2 || self.a.and_imm(false, X16, gp(1), 0xffff);
                debug_assert!(ok);
                let cx = if s == 2 { X16 } else { gp(1) };
                if i.op == Op::Jrcxz {
                    let p = self.a.cbz_fwd(sf, false, cx);
                    self.slot(next);
                    let t = self.a.pos();
                    self.a.fix_bcond(p, t);
                    self.slot(i.target);
                    return;
                }
                if s == 2 {
                    self.a.sub_imm(false, X16, X16, 1);
                    self.a.bfi(true, gp(1), X16, 0, 16);
                    let ok = self.a.and_imm(false, X16, X16, 0xffff);
                    debug_assert!(ok);
                } else {
                    self.a.sub_imm(sf, gp(1), gp(1), 1);
                }
                match c {
                    None => {
                        let p = self.a.cbz_fwd(sf, true, cx);
                        self.slot(next);
                        let t = self.a.pos();
                        self.a.fix_bcond(p, t);
                        self.slot(i.target);
                    }
                    Some(c) => {
                        let p0 = self.a.cbz_fwd(sf, false, cx);
                        let p1 = self.a.bcond_fwd(c);
                        let f = self.a.pos();
                        self.a.fix_bcond(p0, f);
                        self.slot(next);
                        let t = self.a.pos();
                        self.a.fix_bcond(p1, t);
                        self.slot_bcond(i.target, p1);
                    }
                }
            }
            Op::Int3 => self.fixed_fault(addr, Fault::Breakpoint),
            Op::Int => {
                let n = if let Operand::Imm(n) = d { n as u8 } else { 0 };
                self.fixed_fault(addr, Fault::SoftInt(n))
            }
            // far transfers (rare: WoW64's "Heaven's gate" into 64-bit code and back): the
            // interpreter, then the dispatcher at its RIP, which also sees a code-mode change
            // (CpuState::bits32)
            Op::Retf | Op::FarJmp | Op::FarCall => {
                self.helper_inst(addr, i);
                self.a.ldr_uoff(8, X16, ST, off::RIP);
                self.dispatch_exit();
            }
            Op::Ud2 => self.fixed_fault(addr, Fault::InvalidOpcode),
            Op::Hlt => self.fixed_fault(addr, Fault::GeneralProtection),
            // ICEBP: a #DB trap, reported after the instruction
            Op::Icebp => self.fixed_fault(next, Fault::SingleStep),
            Op::Syscall => self.fixed_fault(addr, Fault::Syscall),
            Op::X87(code) => {
                if !self.cfg.interp_only && !self.x87(addr, i, code) {
                    self.helper_inst(addr, i);
                }
            }
            // FNSTSW AX / m16: the status word kept in CpuState (the native x87 paths keep it
            // current); a read of it ran through the helper 0.2 M/s in one game
            // (with the address-size prefix, `Inst::addr_ovr`, or an FS or GS override on
            // the source, `Inst::seg`: the interpreter)
            Op::Movs | Op::Stos | Op::Lods
                if !self.cfg.interp_only && !i.addr_ovr && i.seg == Seg::None =>
            {
                self.string_op(addr, i)
            }
            Op::Tzcnt if s >= 4 && !self.cfg.interp_only => self.tzcnt(i, live, false),
            Op::Lzcnt if s >= 4 && !self.cfg.interp_only => self.tzcnt(i, live, true),
            Op::Popcnt if !self.cfg.interp_only => self.popcnt(i, live),
            // MOVBE r, m / m, r: the bytes reversed (REV, REV16 for a word) (a renderer: 0.9 M
            // of m32/m64 through the helper, x86-emulator.md 10.33)
            Op::Movbe if !self.cfg.interp_only => {
                let v = self.read(&src, s, X16);
                match s {
                    8 => self.a.rev(true, X16, v),
                    4 => self.a.rev(false, X16, v),
                    _ => self.a.rev16(false, X16, v),
                }
                self.write(&d, s, X16);
            }
            Op::Fnstsw if !self.cfg.interp_only => {
                self.a.ldr_uoff(4, X16, ST, off::X87_CW_SW);
                self.a.lsr_imm(false, X16, X16, 16);
                self.write(&d, 2, X16);
            }
            // FLDCW / FNSTCW m16: the control word is the low half of `x87_cw_sw` (the native
            // x87 paths read it at each instruction; nothing else depends on it). Some
            // i386 code switches rounding around float-to-int conversions.
            Op::Fldcw if !self.cfg.interp_only => {
                let v = self.read(&d, 2, X16);
                self.a.ldr_uoff(4, X17, ST, off::X87_CW_SW);
                self.a.bfi(false, X17, v, 0, 16);
                if self.cfg.fp_exceptions != crate::fpx::Switch::Off {
                    // a status flag the new word unmasks is pending (crate::fpx::x87_pending):
                    // generated code is left before the store and the interpreter runs this
                    // FLDCW from the old word (a waiting instruction: run again after the
                    // store it would take the exception at itself) and the code after it
                    // (jit::Jit::run), which delivers it (no flags touched)
                    self.a.bic_lsl(false, X16, X17, X17, 16);
                    assert!(self.a.and_imm(false, X16, X16, 0x3f_0000));
                    let p = self.a.cbz_fwd(false, true, X16);
                    self.faults
                        .push((p, addr, FaultExit::Fixed(super::FP_STEP)));
                }
                self.a.str_uoff(4, X17, ST, off::X87_CW_SW);
            }
            Op::Fnstcw if !self.cfg.interp_only => {
                self.a.ldr_uoff(4, X16, ST, off::X87_CW_SW);
                self.write(&d, 2, X16);
            }
            Op::Cmps | Op::Scas if !self.cfg.interp_only && !i.addr_ovr && i.seg == Seg::None => {
                self.cmps(addr, i)
            }
            Op::Cmpxchg8b16 if s == 8 && is_mem(&d) && !self.cfg.interp_only => {
                self.cmpxchg8b(addr, i, live)
            }
            Op::Cmpxchg8b16 if s == 16 && is_mem(&d) && !self.cfg.interp_only => {
                self.cmpxchg16b(addr, i, live)
            }
            // STMXCSR / LDMXCSR: while generated code runs, MXCSR's IE/ZE/OE/UE/PE live in
            // FPSR (jit::fpsr_to_mxcsr's layout: IOC -> IE, DZC..IXC -> ZE..PE), DE and the
            // control bits in the state's word. As the interpreter, legacy LDMXCSR takes the value
            // as it is (no #GP for reserved bits); VLDMXCSR (translated here too) raises #GP for
            // them, as interp::avx. One benchmark's x64 code ran 5.7 M of each per 50 s through
            // the helper.
            Op::Stmxcsr if is_mem(&d) && !self.cfg.interp_only => {
                // X17 bit 0 = IOC, bits 2..5 = DZC..IXC (the BFIs take only those); under
                // FPCR.FZ a new UFC also reports PE (jit::fpsr_to_mxcsr)
                self.a.mrs_fpsr(X16);
                self.a.ldr_uoff(4, T0, ST, off::MXCSR);
                super::ue_pe(&mut self.a, X16, T0);
                self.a.lsl_imm(false, X17, X16, 1);
                self.a.bfi(false, X17, X16, 0, 1);
                self.a.ldr_uoff(4, X16, ST, off::MXCSR);
                self.a.bfi(false, X16, X17, 0, 1);
                self.a.lsr_imm(false, X17, X17, 2);
                self.a.bfi(false, X16, X17, 2, 4);
                self.write(&d, 4, X16);
            }
            Op::Ldmxcsr if is_mem(&d) && !self.cfg.interp_only => {
                let v = self.read_copy(&d, 4, X16);
                if i.vex != 0 {
                    // VLDMXCSR: #GP for reserved bits, as the VEX interpreter (interp::avx)
                    self.a.tst_imm(false, v, 0xffff_0000);
                    let p = self.a.bcond_fwd(Cond::Ne);
                    self.faults.push((
                        p,
                        addr,
                        FaultExit::Fixed(fault_code(Fault::GeneralProtection)),
                    ));
                }
                self.a.str_uoff(4, v, ST, off::MXCSR);
                self.a.and_imm(false, X17, v, 1);
                self.a.lsr_imm(false, v, v, 1);
                self.a.and_imm(false, v, v, 0x1e);
                self.a.orr(false, X17, X17, v);
                self.a.mrs_fpsr(T0);
                self.a.bfi(false, T0, X17, 0, 5);
                self.a.msr_fpsr(T0);
                // FPCR = the new controls (jit::fpcr_stub; written only when they change)
                self.a.ldr_uoff(4, X16, ST, off::MXCSR);
                let stub = self.stubs.fpcr;
                self.bl_to(stub);
                // DAZ without FTZ: generated code is left here, and the interpreter runs this
                // LDMXCSR again (the same load and store) and the code after it (jit::Jit::run;
                // no flags touched)
                self.a.ldr_uoff(4, X16, ST, off::MXCSR);
                // (`Config::fp_exceptions`: an exception class unmasked, crate::fpx::mode, is
                // left the same way, for the interpreter, which raises it; T0 = 0 only when
                // MXCSR masks all six)
                let unmasked = (self.cfg.fp_exceptions != crate::fpx::Switch::Off).then(|| {
                    assert!(self.a.orr_imm(false, T0, X16, 0xffff_e07f));
                    self.a.add_imm(false, T0, T0, 1);
                    self.a.cbz_fwd(false, true, T0)
                });
                // (Config::afp: DAZ alone is FPCR.FIZ, exact in generated code; the CBNZ of an
                // unmasked class leaves by itself)
                if self.cfg.afp {
                    if let Some(u) = unmasked {
                        self.faults
                            .push((u, addr, FaultExit::Fixed(super::FP_STEP)));
                    }
                } else {
                    let ftz = self.a.tbz_fwd(true, X16, 15);
                    let no_daz = self.a.tbz_fwd(false, X16, 6);
                    let leave = self.a.pos();
                    if let Some(u) = unmasked {
                        self.a.fix_bcond(u, leave);
                    }
                    let p = self.a.bcond_fwd(Cond::Al);
                    self.faults
                        .push((p, addr, FaultExit::Fixed(super::FP_STEP)));
                    let here = self.a.pos();
                    self.a.fix_tbz(ftz, here);
                    self.a.fix_tbz(no_daz, here);
                }
            }
            // RDTSC: the host's virtual counter (crate::interp::rdtsc reads the same one, so
            // values never go backwards between translated and interpreted code). One
            // game ran 0.14 M RDTSC per 100 s through the helper.
            Op::Rdtsc if !self.cfg.interp_only => {
                // after a fence (LFENCE; RDTSC, the ordered-timestamp idiom): read the counter
                // only once every earlier instruction completed (the fence's DMB orders the
                // memory accesses; under fence_lite a fence may have emitted none, so it is here):
                // CNTVCTSS_EL0 with FEAT_ECV (no ISB needed), else ISB + CNTVCT_EL0 (M1). A
                // bare RDTSC, a block's first included, is not ordered on x86 either: one MRS.
                // (fence_lite: right after a fence, the DMB ISH it left out; elsewhere the one an
                // earlier fence owes, CpuState::fence_owed, with an ISB before a plain read)
                if self.fence_adj && self.cfg.fence_lite {
                    self.a.dmb_ish();
                } else if self.cfg.fence_lite {
                    self.a.ldr_uoff(1, X16, ST, off::FENCE_OWED);
                    let paid = self.a.cbz_fwd(false, false, X16);
                    self.a.dmb_ish();
                    if !self.prev_fence {
                        self.a.isb();
                    }
                    self.a.str_uoff(1, ZR, ST, off::FENCE_OWED);
                    let here = self.a.pos();
                    self.a.fix_bcond(paid, here);
                }
                if self.prev_fence && super::has_ecv() {
                    self.a.mrs_cntvctss(X16);
                } else {
                    if self.prev_fence {
                        self.a.isb();
                    }
                    self.a.mrs_cntvct(X16);
                }
                // (TSC-PAUSE: the interpreter's crate::interp::guest_rdtsc scales the same way)
                if self.cfg.tsc_shift != 0 {
                    self.a.lsl_imm(true, X16, X16, self.cfg.tsc_shift as u32);
                }
                self.a.mov(false, gp(0), X16);
                self.a.lsr_imm(true, gp(2), X16, 32);
            }
            _ => {
                if !self.sse(addr, i, live) {
                    self.helper_inst(addr, i);
                }
            }
        }
    }

    fn xsrc(&mut self, o: &Operand, size: u8, align: bool, addr: u64) -> V {
        match *o {
            Operand::Xmm(n) => n as V,
            Operand::Mem(m) => {
                self.vld(size, VB, &m, align && size == 16, addr);
                VB
            }
            _ => VB,
        }
    }

    /// Config::simd_lower: PSHUFD `dn`, `b`, `imm` (and SHUFPS with one register) in one or two
    /// words for the immediates that are a permute of `b` with itself; false for the others.
    fn shuffle1(&mut self, dn: V, b: V, imm: u32) -> bool {
        let a = &mut self.a;
        match imm {
            0xe4 if dn != b => a.vmov(dn, b),
            0xe4 => {}
            0x4e => a.ext(dn, b, b, 8),
            0xb1 => a.rev64_4s(dn, b),
            0x1b => {
                a.rev64_4s(dn, b);
                a.ext(dn, dn, dn, 8);
            }
            0x44 => a.dup_elem(3, dn, b, 0),
            0xee => a.dup_elem(3, dn, b, 1),
            0x50 => a.perm(Perm::Zip1, 2, dn, b, b),
            0xfa => a.perm(Perm::Zip2, 2, dn, b, b),
            0xa0 => a.perm(Perm::Trn1, 2, dn, b, b),
            0xf5 => a.perm(Perm::Trn2, 2, dn, b, b),
            0x88 => a.perm(Perm::Uzp1, 2, dn, b, b),
            0xdd => a.perm(Perm::Uzp2, 2, dn, b, b),
            _ => return false,
        }
        true
    }

    /// Config::shuf_single: XMM `d` holds a copy of XMM `s` (or both of a third), [`Tr::xeq`].
    fn xeq_same(&self, d: V, s: V) -> bool {
        if d >= 16 || s >= 16 {
            return false;
        }
        let (rd, rs) = (self.xeq[d as usize], self.xeq[s as usize]);
        rd == s as u8 || rs == d as u8 || (rd != XEQ_NONE && rd == rs)
    }

    /// Config::shuf_single: [`Tr::xeq`] after instruction `i`: a register-to-register MOVAPS,
    /// MOVUPS, MOVDQA or MOVDQU makes a copy; every XMM register `i` writes loses its copies,
    /// and an instruction whose writes are not known ([`defer::xmm_writes`]) loses them all.
    fn xeq_note(&mut self, i: &Inst) {
        if let (Op::MovX { .. }, Operand::Xmm(d), Operand::Xmm(s)) = (i.op, i.ops[0], i.ops[1])
            && d != s
            && d < 16
            && s < 16
        {
            self.xeq_kill(d);
            let r = self.xeq[s as usize];
            self.xeq[d as usize] = if r == XEQ_NONE { s } else { r };
            return;
        }
        match defer::xmm_writes(i) {
            Some(w) => {
                for n in 0..16u8 {
                    if w & 1 << n != 0 {
                        self.xeq_kill(n);
                    }
                }
            }
            None => self.xeq = [XEQ_NONE; 16],
        }
    }

    fn xeq_kill(&mut self, n: u8) {
        self.xeq[n as usize & 15] = XEQ_NONE;
        for x in self.xeq.iter_mut() {
            if *x == n {
                *x = XEQ_NONE;
            }
        }
    }

    /// `Config::lazy_fault_flags`: forget all intra-block GPR copy aliases.
    pub(super) fn gpr_alias_clear(&mut self) {
        self.gpr_alias = [(GALIAS_NONE, 0); 16];
    }

    /// `Config::lazy_fault_flags`: invalidate every alias involving guest GPR `reg`.
    fn gpr_alias_kill(&mut self, reg: u8) {
        let r = reg & 15;
        self.gpr_alias[r as usize] = (GALIAS_NONE, 0);
        for e in self.gpr_alias.iter_mut() {
            if e.0 == r {
                *e = (GALIAS_NONE, 0);
            }
        }
    }

    /// `Config::lazy_fault_flags`: return another guest GPR currently holding the low `need_size`
    /// bytes (4 or 8) of `reg`, if any. Checks both direct (`gpr_alias[reg]`) and symmetric
    /// (`gpr_alias[k] == reg`) edges.
    pub(super) fn alias_of(&self, reg: u8, need_size: u8) -> Option<u8> {
        if reg >= 16 {
            return None;
        }
        let (src, w) = self.gpr_alias[reg as usize];
        if src < 16 && src != reg && w >= need_size {
            return Some(src);
        }
        for (k, &(s, w)) in self.gpr_alias.iter().enumerate() {
            let k = k as u8;
            if k != reg && s == reg && w >= need_size {
                return Some(k);
            }
        }
        None
    }

    /// `Config::lazy_fault_flags`: update [`Tr::gpr_alias`] after instruction `i`. Fail-closed:
    /// any instruction not in [`Self::gpr_writes_mask`]'s whitelist clears all 16 GPRs.
    fn gpr_alias_note(&mut self, i: &Inst) {
        if !i.lock
            && i.rep == Rep::None
            && i.vex == 0
            && i.op == Op::Mov
            && matches!(i.size, 4 | 8)
            && let (Operand::Gpr { num: d, size: ds }, Operand::Gpr { num: s, size: ss }) =
                (i.ops[0], i.ops[1])
            && ds == i.size
            && ss == i.size
            && d < 16
            && s < 16
        {
            if d == s {
                // `mov r32, r32` zeroes the upper 32 bits, breaking any 64-bit alias!
                if i.size == 4 {
                    self.gpr_alias_kill(d);
                }
            } else {
                self.gpr_alias_kill(d);
                self.gpr_alias[d as usize] = (s, i.size);
            }
            return;
        }
        match Self::gpr_writes_mask(i) {
            Some(w) => {
                for n in 0..16u8 {
                    if w & (1u16 << n) != 0 {
                        self.gpr_alias_kill(n);
                    }
                }
            }
            None => self.gpr_alias_clear(),
        }
    }

    /// Fail-closed whitelist of guest GPRs written by `i` (`None` => clear all 16 GPRs).
    /// Any partial write (`al`/`ah`/`ax`) kills the full GPR bit.
    fn gpr_writes_mask(i: &Inst) -> Option<u16> {
        if i.lock || i.rep != Rep::None || i.op == Op::Jcc {
            return None;
        }
        let dbit = |o: &Operand| match *o {
            Operand::Gpr { num, .. } | Operand::High8(num) if num < 16 => 1u16 << num,
            _ => 0,
        };
        let rsp = 1u16 << reg::RSP;
        let rax = 1u16 << reg::RAX;
        let rdx = 1u16 << reg::RDX;
        let rbp = 1u16 << reg::RBP;
        match i.op {
            Op::Nop
            | Op::Pause
            | Op::Fence
            | Op::Clflush
            | Op::Fwait
            | Op::Cmp
            | Op::Test
            | Op::Bt
            | Op::Clc
            | Op::Stc
            | Op::Cmc
            | Op::Cld
            | Op::Std
            | Op::Sahf
            | Op::Jmp
            | Op::Jrcxz => Some(0),
            Op::MovX { .. }
            | Op::Movss
            | Op::Movsd
            | Op::MovqX
            | Op::MovLo
            | Op::MovHi
            | Op::Movhlps
            | Op::Movlhps
            | Op::Fp(..)
            | Op::Pi(..)
                if matches!(i.ops[0], Operand::Xmm(_) | Operand::Mem(_)) =>
            {
                Some(0)
            }
            Op::Mov
            | Op::Movzx
            | Op::Movsx
            | Op::Movsxd
            | Op::Lea
            | Op::Bswap
            | Op::Cmov
            | Op::Setcc
            | Op::Add
            | Op::Or
            | Op::Adc
            | Op::Sbb
            | Op::And
            | Op::Sub
            | Op::Xor
            | Op::Inc
            | Op::Dec
            | Op::Neg
            | Op::Not
            | Op::Imul
            | Op::Shl
            | Op::Shr
            | Op::Sar
            | Op::Rol
            | Op::Ror
            | Op::Rcl
            | Op::Rcr
            | Op::Shld
            | Op::Shrd
            | Op::Bts
            | Op::Btr
            | Op::Btc
            | Op::Bsf
            | Op::Bsr
            | Op::Tzcnt
            | Op::Lzcnt
            | Op::Popcnt
            | Op::Adx(_)
            | Op::MovdQ => Some(dbit(&i.ops[0])),
            Op::Push | Op::Pushf | Op::Popf => Some(rsp),
            Op::Pop => Some(rsp | dbit(&i.ops[0])),
            Op::Xchg | Op::Xadd => Some(dbit(&i.ops[0]) | dbit(&i.ops[1])),
            Op::Cmpxchg => Some(rax | dbit(&i.ops[0])),
            Op::Mul | Op::Imul1 | Op::Div | Op::Idiv => Some(rax | rdx),
            Op::Cbw | Op::Lahf | Op::Salc | Op::Xlat => Some(rax),
            Op::Cwd => Some(rdx),
            Op::Leave => Some(rsp | rbp),
            _ => None,
        }
    }

    /// Config::simd_lower (SIMDLOWER, docs/designs/xlat-2x-plan.md 9): RCPPS / RSQRTPS of `b`
    /// into VT, the value [`crate::simdl`] gives the interpreter, with no FPSR access. The
    /// special lanes (as [`Tr::rcp_rsqrt_ps`], with RCP's limit at [`crate::simdl::RCP_LIMIT`])
    /// get their result S and mask M first, off the arithmetic's path, and are computed on 1.0,
    /// so the widening sees only normal floats; FRECPE / FRSQRTE then one Newton step in double
    /// are all exact (no flag can be raised, MXCSR.RC changes nothing), and the narrowing back
    /// to single is integer work that truncates: SHRN #29 keeps the fraction and the exponent's
    /// low bits, and one 32-bit SUB rebiases the exponent by 1023 - 127 (896 << 23 is
    /// 0xc000_0000 modulo 2^32) and, for RCP, adds the operand's sign. Scratch v18..v23, T0.
    fn rcp_rsqrt_lowered(&mut self, b: V, rsqrt: bool) {
        const C: V = 19;
        const M: V = 23;
        const S: V = 22;
        let a = &mut self.a;
        a.mov_imm(false, T0, 0x7f80_0000);
        a.dup_gpr(false, C, T0);
        // v21 = zero or denormal operands
        a.vand(21, b, C);
        a.cmeq0_v(2, 21, 21);
        if rsqrt {
            // v18 = NaNs (|b| above the infinity), M = the special lanes (Z, exponent 255,
            // negative), v20 = negative operands
            a.mov_imm(false, T0, 0x7fff_ffff);
            a.dup_gpr(false, 20, T0);
            a.vand(20, b, 20);
            a.cmhi_v(2, 18, 20, C);
            a.vand(M, b, C);
            a.cmeq(2, M, M, C);
            a.vorr(M, M, 21);
            a.cmlt0_v(2, 20, b);
            a.vorr(M, M, 20);
            // S: +0 (+infinity), the default NaN (negative: x86's "real indefinite"), an
            // infinity of its sign (zero or denormal), the NaN quieted
            a.mov_imm(false, T0, 0xffc0_0000);
            a.dup_gpr(false, S, T0);
            a.vand(S, S, 20);
            a.shl_v(4, 20, 20, 31);
            a.vorr(20, 20, C);
            a.bit(S, 20, 21);
        } else {
            // v20 = the sign bits, v18 = NaNs, M = Z or |b| at RCP_LIMIT or above
            a.mov_imm(false, T0, 0x8000_0000);
            a.dup_gpr(false, 20, T0);
            a.vbic(S, b, 20);
            a.cmhi_v(2, 18, S, C);
            a.mov_imm(false, T0, crate::simdl::RCP_LIMIT as u64 - 1);
            a.dup_gpr(false, M, T0);
            a.cmhi_v(2, M, S, M);
            a.vorr(M, M, 21);
            // S: a zero of its sign (a tiny reciprocal, or infinity), an infinity of its sign
            // (zero or denormal), the NaN quieted
            a.vand(20, b, 20);
            a.vorr(C, C, 20);
            a.vmov(S, 20);
            a.bit(S, C, 21);
            // v21 = 0xc000_0000 - the sign: the rebias and the sign in one SUB
            a.mov_imm(false, T0, 0xc000_0000);
            a.dup_gpr(false, 21, T0);
            a.vsub(2, 21, 21, 20);
        }
        a.mov_imm(false, T0, 0x0040_0000);
        a.dup_gpr(false, 19, T0);
        a.vorr(19, 19, b);
        a.bit(S, 19, 18);
        if rsqrt {
            a.mov_imm(false, T0, 0xc000_0000);
            a.dup_gpr(false, 21, T0);
        }
        // the operand, 1.0 in the special lanes, in double: VT the low pair, v18 the high one
        a.mov_imm(false, T0, 1f32.to_bits() as u64);
        a.dup_gpr(false, 20, T0);
        a.bif(20, b, M);
        a.fcvtl_2d(VT, 20);
        a.fcvtl2_2d(18, 20);
        for x in [VT, 18] {
            if rsqrt {
                // x0 = estimate, x1 = x0 * (3 - d * x0 * x0) / 2
                a.frsqrte_2d(19, x);
                a.fmul_v(true, 20, x, 19);
                a.frsqrts_2d(20, 20, 19);
                a.fmul_v(true, x, 19, 20);
            } else {
                // x0 = estimate, x1 = x0 * (2 - d * x0)
                a.frecpe_2d(19, x);
                a.frecps_2d(20, x, 19);
                a.fmul_v(true, x, 19, 20);
            }
        }
        a.shrn_2s(VT, VT, 29);
        a.shrn2_4s(VT, 18, 29);
        a.vsub(2, VT, VT, 21);
        a.bit(VT, S, M);
    }

    /// RCPSS / RSQRTSS: the interpreter's value (interp::f32_op: correctly rounded, within
    /// x86's 1.5 * 2^-12; denormal inputs count as zero, denormal results are zero), and no
    /// MXCSR flags: x86 raises none here. Special operands branch away before the arithmetic
    /// (for RCP also |b| above 2^126, whose reciprocal would be a denormal: zero), so it can
    /// raise IXC only, and the host FPSR (MXCSR's flags while generated code runs) is put back
    /// only when IXC was clear before (an MSR FPSR serializes: [`Tr::rcp_rsqrt_ps`]).
    fn rcp_rsqrt_ss(&mut self, dn: V, b: V, rsqrt: bool, lane: u32) {
        if self.cfg.simd_lower {
            self.rcp_rsqrt_lowered(b, rsqrt);
            self.a.ins(4, dn, lane, VT, 0);
            return;
        }
        let mut done = Vec::new();
        let a = &mut self.a;
        a.fmov_from_fp(false, X17, b);
        a.ubfx(false, X16, X17, 23, 8);
        let zero = a.cbz_fwd(false, false, X16);
        a.cmp_imm(false, X16, 255);
        let naninf = a.bcond_fwd(Cond::Eq);
        let mut indef = Vec::new();
        let mut big = None;
        if rsqrt {
            indef.push(a.tbz_fwd(true, X17, 31));
        } else {
            a.mov_imm(false, X16, 0x7e80_0000);
            a.and_imm(false, T0, X17, 0x7fff_ffff);
            a.cmp(false, T0, X16);
            big = Some(a.bcond_fwd(Cond::Hi));
        }
        a.mrs_fpsr(X16);
        if rsqrt {
            // (1 / sqrt(double(b))) rounded to float, as the interpreter computes it
            a.fcvt_ds(VT, b);
            a.fsqrt_s(true, VT, VT);
            a.mov_imm(true, T0, 1f64.to_bits());
            a.fmov_to_fp(true, VB, T0);
            a.fdiv_s(true, VT, VB, VT);
            a.fcvt_sd(VT, VT);
            a.fmov_from_fp(false, X17, VT);
        } else {
            a.mov_imm(false, T0, 1f32.to_bits() as u64);
            a.fmov_to_fp(false, VT, T0);
            a.fdiv_s(false, VT, VT, b);
            a.fmov_from_fp(false, X17, VT);
        }
        // IXC (FPSR bit 4) was set before: the arithmetic changed nothing
        let skip = a.tbz_fwd(true, X16, 4);
        a.msr_fpsr(X16);
        let here = a.pos();
        a.fix_tbz(skip, here);
        done.push(a.pos());
        a.e(0x1400_0000);
        if let Some(big) = big {
            // |b| above 2^126: the reciprocal is a denormal, i.e. a zero of its sign
            let here = a.pos();
            a.fix_bcond(big, here);
            a.and_imm(false, X17, X17, 0x8000_0000);
            done.push(a.pos());
            a.e(0x1400_0000);
        }
        // zero or denormal: an infinity of its sign
        let here = a.pos();
        a.fix_bcond(zero, here);
        a.and_imm(false, X17, X17, 0x8000_0000);
        a.orr_imm(false, X17, X17, 0x7f80_0000);
        done.push(a.pos());
        a.e(0x1400_0000);
        // NaN: quieted; infinity: RCP 1/inf = signed zero, RSQRT +inf = +0, -inf invalid
        let here = a.pos();
        a.fix_bcond(naninf, here);
        a.tst_imm(false, X17, 0x7f_ffff);
        let inf = a.bcond_fwd(Cond::Eq);
        a.orr_imm(false, X17, X17, 0x40_0000);
        done.push(a.pos());
        a.e(0x1400_0000);
        let here = a.pos();
        a.fix_bcond(inf, here);
        if rsqrt {
            indef.push(a.tbz_fwd(true, X17, 31));
            a.movz(false, X17, 0, 0);
        } else {
            a.and_imm(false, X17, X17, 0x8000_0000);
        }
        done.push(a.pos());
        a.e(0x1400_0000);
        if rsqrt {
            // a negative operand: the default NaN (x86's "real indefinite")
            let here = a.pos();
            for p in indef {
                a.fix_tbz(p, here);
            }
            a.mov_imm(false, X17, 0xffc0_0000);
        }
        let here = a.pos();
        for p in done {
            a.patch(p, a64::b_word(p, here));
        }
        a.fmov_to_fp(false, VT, X17);
        a.ins(4, dn, lane, VT, 0);
    }

    /// RCPPS / RSQRTPS on four lanes at once, each lane the value of [`Tr::rcp_rsqrt_ss`]
    /// (the same arithmetic per lane: FDIV, or FCVTL, FSQRT, FDIV and FCVTN in double), the
    /// special operands chosen by masks instead of branches (x86-emulator.md 10.37).
    ///
    /// x86 raises no flag here, and the host FPSR holds MXCSR's flags while generated code runs.
    /// The lanes whose operand is special (zero, denormal, infinity, NaN; negative for RSQRT;
    /// for RCP also |b| above 2^126, whose reciprocal is a denormal, i.e. zero) are
    /// computed on 1.0 instead, so the arithmetic can raise IXC (inexact) and nothing else, and
    /// every special result is chosen by integer masks (no float compare: an SNaN compare would
    /// raise IOC). FPSR is then written back only when IXC was clear before: an MSR FPSR
    /// serializes the FP pipeline (the pair cost 45-56 ns with the MSR every time, 4 ns without
    /// any FPSR access), and in float code PE is almost always already set.
    /// Scratch v18..v22, T0, X16.
    fn rcp_rsqrt_ps(&mut self, dn: V, b: V, rsqrt: bool) {
        if self.cfg.simd_lower {
            self.rcp_rsqrt_lowered(b, rsqrt);
            self.a.vmov(dn, VT);
            return;
        }
        const C: V = 19;
        let a = &mut self.a;
        a.mrs_fpsr(X16);
        // v19 = the exponent field, v20 = the sign bit
        a.mov_imm(false, T0, 0x7f80_0000);
        a.dup_gpr(false, C, T0);
        a.mov_imm(false, T0, 0x8000_0000);
        a.dup_gpr(false, 20, T0);
        // v21 = the special lanes
        a.vand(22, b, C);
        a.cmeq0_v(2, 21, 22);
        if rsqrt {
            // exponent 255 (infinity, NaN) or a negative operand
            a.cmeq(2, 22, 22, C);
            a.vorr(21, 21, 22);
            a.cmlt0_v(2, 22, b);
            a.vorr(21, 21, 22);
        } else {
            // |b| above 0x7e80_0000: a denormal (zero) reciprocal, or infinity, or NaN
            a.vbic(22, b, 20);
            a.mov_imm(false, T0, 0x7e80_0000);
            a.dup_gpr(false, 18, T0);
            a.cmhi_v(2, 22, 22, 18);
            a.vorr(21, 21, 22);
        }
        // v22 = the operand, 1.0 in the special lanes
        a.mov_imm(false, T0, 1f32.to_bits() as u64);
        a.dup_gpr(false, 22, T0);
        a.bif(22, b, 21);
        if rsqrt {
            // (1 / sqrt(double(b))) rounded to float, two lanes at a time
            a.fcvtl_2d(VT, 22);
            a.fcvtl2_2d(18, 22);
            a.mov_imm(true, T0, 1f64.to_bits());
            a.dup_gpr(true, 22, T0);
            a.fsqrt_v(true, VT, VT);
            a.fsqrt_v(true, 18, 18);
            a.fdiv_v(true, VT, 22, VT);
            a.fdiv_v(true, 18, 22, 18);
            a.fcvtn_2s(VT, VT);
            a.fcvtn2_4s(VT, 18);
        } else {
            a.mov_imm(false, T0, 1f32.to_bits() as u64);
            a.dup_gpr(false, 18, T0);
            a.fdiv_v(false, VT, 18, 22);
        }
        if rsqrt {
            // +infinity: +0
            a.cmeq(2, 21, b, C);
            a.vbic(VT, VT, 21);
            // a negative operand: the default NaN (x86's "real indefinite")
            a.cmlt0_v(2, 21, b);
            a.mov_imm(false, T0, 0xffc0_0000);
            a.dup_gpr(false, 22, T0);
            a.bit(VT, 22, 21);
        } else {
            // |b| above 0x7e80_0000 (a denormal reciprocal, or infinity): a zero of its sign
            a.vbic(21, b, 20);
            a.mov_imm(false, T0, 0x7e80_0000);
            a.dup_gpr(false, 22, T0);
            a.cmhi_v(2, 21, 21, 22);
            a.vand(22, b, 20);
            a.bit(VT, 22, 21);
        }
        // a zero or denormal operand: an infinity of its sign
        a.cmtst_v(2, 21, b, C);
        a.vand(22, b, 20);
        a.vorr(22, 22, C);
        a.bif(VT, 22, 21);
        // a NaN operand (|b| above the infinity): itself, quieted
        a.vbic(21, b, 20);
        a.cmhi_v(2, 21, 21, C);
        a.mov_imm(false, T0, 0x0040_0000);
        a.dup_gpr(false, 22, T0);
        a.vorr(22, 22, b);
        a.bit(VT, 22, 21);
        // IXC (FPSR bit 4) was set before: the arithmetic changed nothing
        let skip = a.tbz_fwd(true, X16, 4);
        a.msr_fpsr(X16);
        let here = a.pos();
        a.fix_tbz(skip, here);
        a.vmov(dn, VT);
    }

    /// Branch to the out-of-line NaN fixup when the result in VT has a NaN lane (rare): a
    /// NaN-propagating max across lanes and a self-compare.
    fn nan_check_body(&mut self, dbl: bool, scalar: bool, a: Option<V>, b: V) {
        if self.defer_acc(dbl, VT, None) {
            // (a deferred run: checked once at its end, defer.rs)
            return;
        }
        let c = if scalar {
            self.a.fcmp_s(dbl, VT, VT);
            Cond::Vs
        } else {
            self.a.nan_lanes(self.cfg.afp, dbl, 18, VT)
        };
        let p = self.a.bcond_fwd(c);
        let ret = self.a.pos();
        self.nan_slow.push((p, ret, dbl, a, b));
    }

    /// [`Tr::nan_check_body`] under cause nan_check (x86-emulator.md 10.46).
    fn nan_check(&mut self, dbl: bool, scalar: bool, a: Option<V>, b: V) {
        let k = self.a.tag(cause::NAN_CHECK);
        self.nan_check_body(dbl, scalar, a, b);
        self.a.untag(k);
    }

    /// x86 NaN results: a NaN operand propagates quieted (the first one wins), and an invalid
    /// operation yields the negative "real indefinite" instead of Arm's positive default NaN.
    fn nan_fixup_body(&mut self, dbl: bool, a: Option<V>, b: V, sc: [V; 5]) {
        let [s0, s1, s2, s3, s4] = sc;
        let (dn, qb) = if dbl {
            (data::F64_DNAN, data::F64_QBIT)
        } else {
            (data::F32_DNAN, data::F32_QBIT)
        };
        // the operation itself set MXCSR's flags (FPSR); these compares look at every lane
        // (also those a scalar operation ignores) and must not add IE for their SNaNs
        self.a.mrs_fpsr(X16);
        self.a.fcmeq_v(dbl, s0, VT, VT);
        self.a.vldr(16, s1, TBL, dn);
        self.a.vldr(16, s2, TBL, qb);
        self.a.fcmeq_v(dbl, s3, b, b);
        self.a.vorr(s4, b, s2);
        self.a.bif(s1, s4, s3);
        if let Some(a) = a {
            self.a.fcmeq_v(dbl, s3, a, a);
            self.a.vorr(s4, a, s2);
            self.a.bif(s1, s4, s3);
        }
        self.a.bif(VT, s1, s0);
        self.a.msr_fpsr(X16);
    }

    /// [`Tr::nan_fixup_body`] under cause nan_check (x86-emulator.md 10.46) with default scratch.
    fn nan_fixup(&mut self, dbl: bool, a: Option<V>, b: V) {
        self.nan_fixup_with(dbl, a, b, [18, 19, 20, 21, 22]);
    }

    /// [`Tr::nan_fixup_body`] under cause nan_check with caller-selected scratch registers `sc`.
    pub(super) fn nan_fixup_with(&mut self, dbl: bool, a: Option<V>, b: V, sc: [V; 5]) {
        let k = self.a.tag(cause::NAN_CHECK);
        self.nan_fixup_body(dbl, a, b, sc);
        self.a.untag(k);
    }

    /// `Config::vra`: choose 5 scratch registers in `v18..v31 \ avoid` for a self-contained
    /// out-of-line NaN fixup stub, preferring registers not named by the tail's `InsnState`.
    /// If any chosen scratch overlaps the tail's `InsnState` (rare, e.g. 8 dirty uppers), flush
    /// only those overlapping dirty copies to `CpuState` and open a narrowed tail bounds entry so
    /// both `statemap::check` and any `FPCR.IOE`/`IDE` trap inside the stub remain exact.
    fn nan_stub_begin(&mut self, avoid: u32) -> [V; 5] {
        let tail_idx = self.bounds.len().checked_sub(1).map(|k| k as u32);
        let tail_st =
            tail_idx.and_then(|idx| self.states.last().filter(|s| s.0 == idx).map(|s| s.1));
        let protect = tail_st.map_or(0u32, |st| st.named().2);
        let mut sc = [0u32; 5];
        let mut n = 0usize;
        for pass in 0..2 {
            for r in 18..32u32 {
                if n == 5 {
                    break;
                }
                if avoid & (1 << r) != 0 {
                    continue;
                }
                if pass == 0 && protect & (1 << r) != 0 {
                    continue;
                }
                if sc[..n].contains(&r) {
                    continue;
                }
                sc[n] = r;
                n += 1;
            }
        }
        assert_eq!(
            n, 5,
            "VRA nan_stub_begin: fewer than 5 scratch regs available"
        );
        if let Some(st) = tail_st {
            let sc_mask = sc.iter().fold(0u32, |m, &r| m | 1 << r);
            if protect & sc_mask != 0 {
                let mut overlap_ymm = 0u16;
                for k in 0..16 {
                    if st.ymm_dirty & (1 << k) != 0
                        && st.ymm_reg[k] < 32
                        && sc_mask & (1 << st.ymm_reg[k]) != 0
                    {
                        overlap_ymm |= 1 << k;
                    }
                }
                let mut overlap_mm = 0u8;
                for k in 0..8 {
                    if st.mm_dirty & (1 << k) != 0
                        && st.mm_reg[k] < 32
                        && sc_mask & (1 << st.mm_reg[k]) != 0
                    {
                        overlap_mm |= 1 << k;
                    }
                }
                if overlap_ymm != 0 {
                    self.ystore(overlap_ymm, &st.ymm_reg);
                }
                if overlap_mm != 0 {
                    for k in 0..8u8 {
                        if overlap_mm & (1 << k) != 0 {
                            self.a
                                .vstr(8, st.mm_reg[k as usize] as V, ST, mmx::mm_off(k));
                        }
                    }
                }
                let st_stub = super::statemap::InsnState {
                    ymm_dirty: st.ymm_dirty & !overlap_ymm,
                    mm_dirty: st.mm_dirty & !overlap_mm,
                    ..st
                };
                let g = self.bounds.last().expect("tail_bound pushed").1;
                self.bounds.push((self.a.pos() as u32, g));
                if !st_stub.is_canonical() {
                    self.states.push(((self.bounds.len() - 1) as u32, st_stub));
                }
            }
        }
        sc
    }

    fn save_nan_sc(&mut self, sc: [V; 5]) {
        let base = super::FRAME_NAN as i32;
        self.a.stp_q(sc[0], sc[1], a64::SP, base);
        self.a.stp_q(sc[2], sc[3], a64::SP, base + 32);
        self.a.vstr(16, sc[4], a64::SP, super::FRAME_NAN + 64);
    }

    fn restore_nan_sc(&mut self, sc: [V; 5]) {
        let base = super::FRAME_NAN as i32;
        self.a.ldp_q(sc[0], sc[1], a64::SP, base);
        self.a.ldp_q(sc[2], sc[3], a64::SP, base + 32);
        self.a.vldr(16, sc[4], a64::SP, super::FRAME_NAN + 64);
    }

    #[cfg(debug_assertions)]
    fn check_nan_stub_effects(&self, s0: usize, sc: [V; 5], hi_out_mask: u32) {
        let sc_mask = sc.iter().fold(0u32, |m, &r| m | 1 << r);
        let allowed = (1u32 << VT) | (1u32 << VB) | sc_mask | hi_out_mask;
        for (wi, &w) in self.a.code.iter().enumerate().skip(s0 / 4) {
            let hit = super::statemap::effects(w).v & !allowed;
            assert_eq!(
                hit, 0,
                "VRA debug guard: nan_stub word {wi} ({w:#010x}) wrote {hit:#010x} outside \
                 allowed {allowed:#010x}"
            );
        }
    }

    /// `Config::exact_de`: set MXCSR.DE when one of `regs` (the operands: lane 0 if `scalar`,
    /// every lane otherwise) is a denormal, in a lane without a NaN operand (a QNaN takes
    /// precedence; SNaNs raise IE instead). `sqrt`: a negative operand is invalid, no DE.
    /// `div`: a zero divisor (the last of `regs`) raises ZE, no DE.
    fn de_check_body(&mut self, dbl: bool, scalar: bool, regs: &[V], sqrt: bool, div: bool) {
        if !self.cfg.exact_de {
            return;
        }
        // DAZ: denormal operands are zeros and raise no DE
        self.a.ldr_uoff(4, X16, ST, off::MXCSR);
        let daz = self.a.tbz_fwd(true, X16, 6);
        let top = if dbl { 63 } else { 31 };
        // NaN: the bits shifted left by one (sign dropped) above the infinity's
        let nan_lim: u64 = if dbl {
            0xffe0_0000_0000_0000
        } else {
            0xff00_0000
        };
        let mut hits = Vec::new();
        let mut skips19 = Vec::new();
        let mut skips14 = Vec::new();
        if scalar {
            self.a.mov_imm(dbl, X17, nan_lim);
            if div && let Some(&v) = regs.last() {
                self.a.fmov_from_fp(dbl, X16, v);
                self.a.lsl_imm(dbl, X16, X16, 1);
                skips19.push(self.a.cbz_fwd(dbl, false, X16));
            }
            for &v in regs {
                self.a.fmov_from_fp(dbl, X16, v);
                if sqrt {
                    skips14.push(self.a.tbz_fwd(true, X16, top));
                }
                self.a.lsl_imm(dbl, X16, X16, 1);
                self.a.cmp(dbl, X16, X17);
                skips19.push(self.a.bcond_fwd(Cond::Hi));
            }
            for &v in regs {
                // denormal: exponent zero, fraction nonzero
                self.a.fmov_from_fp(dbl, X16, v);
                self.a.lsl_imm(dbl, X16, X16, 1);
                let zero = self.a.cbz_fwd(dbl, false, X16);
                self.a.lsr_imm(dbl, X16, X16, if dbl { 53 } else { 24 });
                hits.push(self.a.cbz_fwd(dbl, false, X16));
                let here = self.a.pos();
                self.a.fix_bcond(zero, here);
            }
        } else {
            let (sz, esize) = if dbl { (3, 8) } else { (2, 4) };
            // v22 = the NaN limit in every lane, v23 = lanes with a NaN (or a negative sqrt
            // operand), v20 = lanes with a denormal
            self.a.mov_imm(true, X16, nan_lim);
            self.a.dup_gpr(dbl, 22, X16);
            self.a.vzero(23);
            self.a.vzero(20);
            for &v in regs {
                self.a.shl_v(esize, 21, v, 1);
                self.a.cmhi_v(sz, 19, 21, 22);
                self.a.vorr(23, 23, 19);
                if sqrt {
                    self.a.cmlt0_v(sz, 19, v);
                    self.a.vorr(23, 23, 19);
                }
                self.a.ushr_v(esize, 19, 21, if dbl { 53 } else { 24 });
                self.a.cmeq0_v(sz, 19, 19);
                self.a.cmtst_v(sz, 21, 21, 21);
                self.a.vand(21, 21, 19);
                self.a.vorr(20, 20, 21);
            }
            if div && let Some(&v) = regs.last() {
                self.a.shl_v(esize, 21, v, 1);
                self.a.cmeq0_v(sz, 19, 21);
                self.a.vorr(23, 23, 19);
            }
            self.a.vbic(20, 20, 23);
            self.a.umaxv_s(20, 20);
            self.a.fmov_from_fp(false, X16, 20);
            hits.push(self.a.cbz_fwd(false, true, X16));
        }
        let done = self.a.bcond_fwd(Cond::Al);
        let set = self.a.pos();
        for p in hits {
            self.a.fix_bcond(p, set);
        }
        self.a.ldr_uoff(4, X16, ST, off::MXCSR);
        self.a.orr_imm(false, X16, X16, 2);
        self.a.str_uoff(4, X16, ST, off::MXCSR);
        let here = self.a.pos();
        self.a.fix_bcond(done, here);
        for p in skips19 {
            self.a.fix_bcond(p, here);
        }
        for p in skips14 {
            self.a.fix_tbz(p, here);
        }
        self.a.fix_tbz(daz, here);
    }

    /// [`Tr::de_check_body`] under cause nan_check (x86-emulator.md 10.46).
    fn de_check(&mut self, dbl: bool, scalar: bool, regs: &[V], sqrt: bool, div: bool) {
        let k = self.a.tag(cause::NAN_CHECK);
        self.de_check_body(dbl, scalar, regs, sqrt, div);
        self.a.untag(k);
    }

    /// `rd` = the double (`dbl`) or single in lane 0 of `b` converted to a 64-bit (`sf`) or
    /// 32-bit integer, toward zero (`trunc`) or to nearest-even, with x86's results: the
    /// integer indefinite (sign bit only) for NaN and out-of-range values, where AArch64
    /// saturates (NaN -> 0). A 32-bit conversion's flags are x86's (IOC = IE out of range,
    /// IXC = PE only when in range): INT_MIN saturation is the indefinite already, INT_MAX
    /// saturation and NaN become it. Scratch: X17, T0, VT (`b` must not be VT).
    fn f2i(&mut self, trunc: bool, dbl: bool, sf: bool, rd: R, b: V) {
        self.a
            .mov_imm(true, X17, if sf { 1 << 63 } else { 0x8000_0000 });
        if sf {
            self.a.fcvt_i64(trunc, dbl, rd, b);
            self.a.fcmp_s(dbl, b, b);
            self.a.csel(true, rd, X17, rd, Cond::Vs);
            self.a.mov_imm(true, T0, i64::MAX as u64);
            self.a.cmp(true, rd, T0);
            self.a.csel(true, rd, X17, rd, Cond::Eq);
        } else {
            self.a.fcvt_i32(trunc, dbl, rd, b);
            let limit = match (dbl, trunc) {
                (false, _) => 2147483648f32.to_bits() as u64,
                (true, true) => 2147483648f64.to_bits(),
                (true, false) => 2147483647.5f64.to_bits(),
            };
            self.a.mov_imm(true, T0, limit);
            self.a.fmov_to_fp(dbl, VT, T0);
            self.a.fcmp_s(dbl, b, VT);
            self.a.csel(false, rd, X17, rd, Cond::Ge);
            self.a.fcmp_s(dbl, b, b);
            self.a.csel(false, rd, X17, rd, Cond::Vs);
        }
    }

    /// Translated x87 code computes as the interpreter only under the host's default FPCR
    /// (round to nearest, no flushing: its TwoSum/FMA residuals, denormal loads and stores,
    /// x87 status flags from FPSR), while generated code otherwise runs under MXCSR's controls
    /// (jit::fpcr_stub). An x87 zone switches FPCR to the default at its start (`enter`) and
    /// back at its end when MXCSR's controls are not the default (one load and two branches
    /// otherwise; no flags touched: guest flags may live in NZCV). A zone starts at an x87
    /// instruction and runs on over instructions without SSE/AVX float work up to the block's
    /// end (an MSR FPCR costs ~30 ns on this M2). Helpers inside keep its FPCR
    /// (jit::build_stubs). `Config::x87_fz_fast`: only a directed RC or FTZ alone switches.
    /// Where the stubs arm the hardware path's trap enables (`Stubs::hw`), an unmasked MXCSR
    /// class switches too (one more word: the masks inverted first), so that no trap reaches x87
    /// code.
    fn x87_zone_body(&mut self, enter: bool) {
        self.a.ldr_uoff(4, X16, ST, off::MXCSR);
        let hw = self.stubs.hw != 0;
        if self.cfg.x87_fz_fast {
            // a directed RC, or FTZ alone (its FPCR.IDE traps must never reach x87 code,
            // whose instructions are not restartable at every float operation)
            if hw {
                assert!(self.a.eor_imm(false, X17, X16, 0x1f80));
                assert!(self.a.and_imm(false, X17, X17, 0x7f80));
            } else {
                assert!(self.a.and_imm(false, X17, X16, 0x6000));
            }
            let directed = self.a.cbz_fwd(false, true, X17);
            let no_ftz = self.a.tbz_fwd(false, X16, 15);
            let daz = self.a.tbz_fwd(true, X16, 6);
            let here = self.a.pos();
            self.a.fix_bcond(directed, here);
            if enter {
                self.a.msr_fpcr(31);
                if self.cfg.afpcr {
                    self.a.msr_afpcr(31);
                }
            } else {
                let stub = self.stubs.fpcr;
                self.bl_to(stub);
            }
            let here = self.a.pos();
            self.a.fix_tbz(no_ftz, here);
            self.a.fix_tbz(daz, here);
            return;
        }
        let daz = self.a.tbz_fwd(true, X16, 6);
        if hw {
            assert!(self.a.eor_imm(false, X17, X16, 0x1f80));
            assert!(self.a.and_imm(false, X17, X17, 0xff80));
        } else {
            assert!(self.a.and_imm(false, X17, X16, 0xe000));
        }
        let default = self.a.cbz_fwd(false, false, X17);
        let here = self.a.pos();
        self.a.fix_tbz(daz, here);
        if enter {
            self.a.msr_fpcr(31);
            if self.cfg.afpcr {
                self.a.msr_afpcr(31);
            }
        } else {
            let stub = self.stubs.fpcr;
            self.bl_to(stub);
        }
        let here = self.a.pos();
        self.a.fix_bcond(default, here);
    }

    /// `Config::x87_zone_links` applies to this block.
    fn zone_links(&self) -> bool {
        self.cfg.x87_zone_links && self.cfg.link && !self.cfg.single_step && !self.cfg.interp_only
    }

    /// The block's last instruction `i` keeps an open x87 zone: a direct JMP or Jcc, whose
    /// exits close it on their own paths ([`Tr::zone_exit`]).
    fn zone_exits(&self, i: &Inst) -> bool {
        self.zone_links()
            && match i.op {
                Op::Jcc => true,
                Op::Jmp => !(self.cfg.inline_ec && self.jit.is_native(i.target)),
                _ => false,
            }
    }

    /// An exit to `target` from inside an x87 zone: the express word (a NOP that
    /// `Jit::zone_express` patches into a branch to the target's code past its zone switch),
    /// then the zone's end and the link slot. `bc`: the B.cond that branches here.
    fn zone_exit(&mut self, target: u64, bc: Option<usize>) {
        let k = self.a.tag(cause::LINK);
        // (NZCV-CARRIER: a parity condition's compare clobbered the carrier: back before the
        // express word, whose B.cond then branches past it and is never retargeted)
        let back = self.nz_back.take();
        if let Some(r) = back {
            self.a.msr_nzcv(r);
        }
        let xs = self.a.pos();
        self.a.e(a64::NOP);
        self.a.untag(k);
        self.x87_zone(false);
        let s = self.a.pos();
        self.slot(target);
        self.nz_back = back;
        self.zone_x
            .push((xs as u32, s as u32, bc.map(|p| p as u32)));
    }

    /// A direct JMP or Jcc (`next`: the fall-through) translated inside an x87 zone
    /// ([`Tr::zone_exits`]): every exit leaves the zone on its own path, and a branch back to
    /// this block's entry goes to the checked stub ([`Tr::zone_stub`]) when the block has
    /// code past a zone switch, else leaves the zone first.
    fn zone_branch(&mut self, i: &Inst, next: u64) {
        self.x87z = false;
        let jcc = i.op == Op::Jcc;
        let reads = |t: &mut Self, a: u64| {
            if a == t.start {
                t.entry_live
            } else {
                t.jit.live_in(a, 2) != 0
            }
        };
        let carry = self.carrier && (reads(self, i.target) || jcc && reads(self, next));
        if carry {
            // NZCV-CARRIER: every exit takes the carrier and its record form, converted once
            // before the B.cond: an express word enters its target past the entry's save
            // (Jit::zone_express, which may point the B.cond straight at it)
            let held = self.nz_cur;
            self.carrier_out(held);
            self.carrier_save();
            if jcc {
                self.carrier_cond_prep(i.cc);
            }
            self.carried = true;
        }
        self.zone_branch_body(i, next);
        if carry {
            self.nz_back = None;
            self.known = None;
        }
    }

    /// [Tr::zone_branch]'s exits.
    fn zone_branch_body(&mut self, i: &Inst, next: u64) {
        let cond = (i.op == Op::Jcc).then(|| self.cond(i.cc));
        self.fop_clear_if_dirty();
        if i.target == self.start && self.zone_in.is_some() {
            if let (Some(r), Some(c)) = (self.nz_back, cond) {
                let p = self.a.bcond_fwd(c.invert());
                self.a.msr_nzcv(r);
                let q = self.a.bcond_fwd(Cond::Al);
                self.zone_self.push(q);
                let here = self.a.pos();
                self.a.fix_bcond(p, here);
            } else {
                let p = self.a.bcond_fwd(cond.unwrap_or(Cond::Al));
                self.zone_self.push(p);
            }
        } else if i.target == self.start {
            // (the zone's end touches no flag: the condition stays in NZCV)
            self.x87_zone(false);
            match cond {
                Some(c) => self.carrier_branch(c, self.nz_back, 0),
                None => {
                    let from = self.a.pos();
                    self.a.b(from, 0);
                }
            }
            if cond.is_some() {
                self.slot(next);
            }
            return;
        } else if let Some(c) = cond {
            let p = self.a.bcond_fwd(c);
            self.zone_exit(next, None);
            let t = self.a.pos();
            self.a.fix_bcond(p, t);
            self.zone_exit(i.target, Some(p));
            return;
        } else {
            self.zone_exit(i.target, None);
            return;
        }
        if cond.is_some() {
            self.zone_exit(next, None);
        }
    }

    /// The entry from a back edge still in an x87 zone (`Out::zone_entry`): the safe-point
    /// check, then the code at `zi` past the first instruction's zone switch; a pending
    /// request leaves the zone and takes the block's own entry (whose check exits). Returns
    /// (`zi`, the stub's offset); the block's own back edges in a zone branch here.
    fn zone_stub(&mut self, zi: usize) -> (u32, u32) {
        let k = self.a.tag(cause::ENTRY);
        let zc = self.a.pos();
        self.a.ldr_uoff(1, X16, ST, crate::state::off::PENDING);
        let p = self.a.cbz_fwd(false, true, X16);
        let from = self.a.pos();
        self.a.b(from, zi);
        let here = self.a.pos();
        self.a.fix_bcond(p, here);
        self.a.untag(k);
        self.x87_zone(false);
        let k = self.a.tag(cause::ENTRY);
        let from = self.a.pos();
        self.a.b(from, 0);
        self.a.untag(k);
        for q in std::mem::take(&mut self.zone_self) {
            self.a.fix_bcond(q, zc);
        }
        (zi as u32, zc as u32)
    }

    /// [`Tr::x87_zone_body`] under cause fpcr (x86-emulator.md 10.46).
    fn x87_zone(&mut self, enter: bool) {
        // (Config::ywb: the zone's code and its FPCR stub share v24..v31)
        if self.cfg.ywb || (self.cfg.vra && self.yc.has_dirty()) {
            self.yflush();
        }
        // (Config::mmxv: the switch, before the next instruction's code, may call the stub)
        self.mflush();
        self.yc.drop_mm();
        let k = self.a.tag(cause::FPCR);
        self.x87_zone_body(enter);
        self.a.untag(k);
    }

    /// A branch (B.NE, to be fixed up by [`Tr::slow_tail`]) taken when MXCSR's RC is not
    /// round-to-nearest: the non-truncating float -> integer conversions round by RC
    /// (crate::interp::cvt_mode), which only the interpreter does. Before any state changes.
    fn rc_not_nearest(&mut self) -> usize {
        self.a.ldr_uoff(4, X16, ST, off::MXCSR);
        self.a.tst_imm(false, X16, 0x6000);
        self.a.bcond_fwd(Cond::Ne)
    }

    /// `vd` = the four singles of `b` converted to 32-bit integers (CVTPS2DQ: FCVTNS, so
    /// MXCSR.RC must be nearest; CVTTPS2DQ: FCVTZS), with x86's integer indefinite for NaN
    /// and INT_MAX-saturated lanes. Scratch VT, v19-v21, X16 (`b` none of them).
    fn cvt_ps2dq(&mut self, trunc: bool, vd: V, b: V) {
        self.a.fcvt_4s(trunc, VT, b);
        self.a.mov_imm(false, X16, 0x7fff_ffff);
        self.a.dup_gpr(false, 20, X16);
        self.a.cmeq(2, 21, VT, 20);
        self.a.fcmeq_v(false, 19, b, b);
        self.a.vbic(19, 19, 21);
        self.a.vnot(20, 20);
        self.a.bsl(19, VT, 20);
        self.a.vmov(vd, 19);
    }

    /// DPPS (four singles) or DPPD (`dbl`, two doubles) of `a` and `b` by `imm` into the
    /// scratch register `vd`, as interp::sse4's: the products of the lanes imm8 bits 4.. select
    /// (the others +0.0 without a multiplication: both operands' lanes are zeroed first, so
    /// they raise no flag), summed as (t0 + t1) + (t2 + t3) (FADDP, then a scalar FADDP), the
    /// sum in the lanes imm8 bits 0.. select and +0.0 in the others. Returns the B.VS taken
    /// for a NaN sum, before `vd` is complete (x86's NaN results: the caller re-runs the
    /// instruction in the interpreter; with no NaN anywhere the host's flags are x86's). No DE
    /// check: callers take it only without `exact_de`. Scratch v19-v21.
    fn dp(&mut self, dbl: bool, imm: u32, vd: V, a: V, b: V) -> usize {
        let (n, esz) = if dbl { (2, 8) } else { (4, 4) };
        let full = (1 << n) - 1;
        let (x, y) = if imm >> 4 & full == full {
            (a, b)
        } else {
            self.a.vmov(20, a);
            self.a.vmov(21, b);
            for k in 0..n {
                if imm >> (4 + k) & 1 == 0 {
                    self.a.ins_gpr(esz, 20, k, ZR);
                    self.a.ins_gpr(esz, 21, k, ZR);
                }
            }
            (20, 21)
        };
        self.a.fmul_v(dbl, 19, x, y);
        if !dbl {
            self.a.faddp_v(false, 19, 19, 19);
        }
        self.a.faddp_s(dbl, vd, 19);
        self.a.fcmp_s(dbl, vd, vd);
        let p = self.a.bcond_fwd(Cond::Vs);
        if dbl {
            self.a.ins(8, vd, 1, vd, 0);
        } else {
            self.a.dup_s(vd, vd, 0);
        }
        for k in 0..n {
            if imm >> k & 1 == 0 {
                self.a.ins_gpr(esz, vd, k, ZR);
            }
        }
        p
    }

    /// `v` = the sign bits of the even lanes (ADDSUBPD: lane 0 of two doubles; ADDSUBPS:
    /// lanes 0 and 2 of four singles). Scratch X16.
    fn addsub_mask(&mut self, dbl: bool, v: V) {
        if dbl {
            self.a.mov_imm(true, X16, 1 << 63);
            self.a.fmov_to_fp(true, v, X16);
        } else {
            self.a.mov_imm(true, X16, 0x8000_0000);
            self.a.dup_gpr(true, v, X16);
        }
    }

    /// End of a fast path whose branch `p` goes to the interpreter helper for `i`.
    fn slow_tail(&mut self, addr: u64, i: &Inst, p: usize) {
        if self.cfg.ywb {
            // (Config::ywb: the helper finds the halves as at the instruction's start, and the
            // fast path's unstored ones stay in their registers on both paths)
            self.escape(addr, i, &[p], None);
            return;
        }
        let stale = self.fop_stale;
        let done = self.a.bcond_fwd(Cond::Al);
        let here = self.a.pos();
        self.a.fix_bcond(p, here);
        self.helper_inst(addr, i);
        let here = self.a.pos();
        self.a.fix_bcond(done, here);
        self.fop_stale = stale;
    }

    /// Native SSE translation; false when the instruction must use the helper.
    fn sse(&mut self, addr: u64, i: &Inst, live: u64) -> bool {
        let [d, src, third] = i.ops;
        let imm = if let Operand::Imm(v) = third {
            v as u32
        } else {
            0
        };
        let dx = if let Operand::Xmm(n) = d {
            Some(n as V)
        } else {
            None
        };
        match i.op {
            Op::MovX { aligned } => match (d, src) {
                (Operand::Xmm(dn), Operand::Xmm(sn)) => {
                    if dn != sn {
                        self.a.vmov(dn as V, sn as V);
                    }
                }
                (Operand::Xmm(dn), Operand::Mem(m)) => self.vld(16, dn as V, &m, aligned, addr),
                (Operand::Mem(m), Operand::Xmm(sn)) => self.vst(16, sn as V, &m, aligned, addr),
                _ => return false,
            },
            Op::Movss | Op::Movsd => {
                let w = if i.op == Op::Movss { 4 } else { 8 };
                match (d, src) {
                    (Operand::Mem(m), Operand::Xmm(sn)) => self.vst(w, sn as V, &m, false, addr),
                    (Operand::Xmm(dn), Operand::Mem(m)) => self.vld(w, dn as V, &m, false, addr),
                    (Operand::Xmm(dn), Operand::Xmm(sn)) => self.a.ins(w, dn as V, 0, sn as V, 0),
                    _ => return false,
                }
            }
            Op::MovdQ => {
                let dbl = i.size == 8;
                match (d, src) {
                    (Operand::Xmm(dn), Operand::Gpr { num, .. }) => {
                        self.a.fmov_to_fp(dbl, dn as V, gp(num))
                    }
                    (Operand::Xmm(dn), Operand::Mem(m)) => {
                        self.vld(i.size, dn as V, &m, false, addr)
                    }
                    (Operand::Gpr { num, .. }, Operand::Xmm(sn)) => {
                        self.a.fmov_from_fp(dbl, gp(num), sn as V)
                    }
                    (Operand::Mem(m), Operand::Xmm(sn)) => {
                        self.vst(i.size, sn as V, &m, false, addr)
                    }
                    _ => return false,
                }
            }
            Op::MovqX => match (d, src) {
                (Operand::Xmm(dn), Operand::Xmm(sn)) => self.a.fmov_d(dn as V, sn as V),
                (Operand::Xmm(dn), Operand::Mem(m)) => self.vld(8, dn as V, &m, false, addr),
                (Operand::Mem(m), Operand::Xmm(sn)) => self.vst(8, sn as V, &m, false, addr),
                _ => return false,
            },
            Op::MovLo | Op::MovHi => {
                let lane = (i.op == Op::MovHi) as u32;
                match (d, src) {
                    (Operand::Xmm(dn), Operand::Mem(m)) => {
                        self.vld(8, VB, &m, false, addr);
                        self.a.ins(8, dn as V, lane, VB, 0);
                    }
                    (Operand::Mem(m), Operand::Xmm(sn)) => {
                        if lane == 0 {
                            self.vst(8, sn as V, &m, false, addr);
                        } else {
                            self.a.ins(8, VT, 0, sn as V, 1);
                            self.vst(8, VT, &m, false, addr);
                        }
                    }
                    _ => return false,
                }
            }
            Op::Movhlps | Op::Movlhps => {
                let (Some(dn), Operand::Xmm(sn)) = (dx, src) else {
                    return false;
                };
                if i.op == Op::Movhlps {
                    self.a.ins(8, dn, 0, sn as V, 1);
                } else {
                    self.a.ins(8, dn, 1, sn as V, 0);
                }
            }
            // PACKSSWB / PACKSSDW / PACKUSWB: both halves narrowed with saturation (VT: the
            // source may be the destination)
            // PMULHW / PMULHUW: the high halves of the 32-bit products (SMULL/UMULL{2}, UZP2);
            // PMADDWD: pairwise sums of the signed products (ADDP wraps, as x86 does for two
            // products of -32768 * -32768). One game ran 29 M PMADDWD and 5.8 M PMULHW per
            // 100 s through the helper.
            Op::Pi(p @ (Pi::MulHi16(_) | Pi::Maddwd)) => {
                let Some(dn) = dx else { return false };
                let b = self.xsrc(&src, 16, true, addr);
                let signed = p != Pi::MulHi16(false);
                self.a.mull(signed, false, 1, VT, dn, b);
                self.a.mull(signed, true, 1, 20, dn, b);
                if p == Pi::Maddwd {
                    self.a.addp(2, dn, VT, 20);
                } else {
                    self.a.uzp2(1, dn, VT, 20);
                }
            }
            // PSADBW: per 64-bit half, the sum of the bytes' absolute differences (UABD, then
            // three widening pairwise adds), the legacy and VEX forms
            // (x86-emulator.md 10.28)
            Op::Pi(Pi::Sadbw) => {
                let Some(dn) = dx else { return false };
                let b = self.xsrc(&src, 16, true, addr);
                self.a.abd(false, 0, VT, dn, b);
                self.a.addlp(false, 0, VT, VT);
                self.a.addlp(false, 1, VT, VT);
                self.a.addlp(false, 2, dn, VT);
            }
            // PMADDUBSW: the destination's unsigned bytes times the source's signed ones (each
            // product fits 16 bits), adjacent products summed with signed saturation (SADDLP
            // to 32 bits, SQXTN back), the legacy and VEX forms
            Op::Vx(Vx::Pmaddubsw) => {
                let Some(dn) = dx else { return false };
                let b = self.xsrc(&src, 16, true, addr);
                self.a.xtl(false, 0, VT, dn);
                self.a.xtl(true, 0, 20, b);
                self.a.mul_v(1, VT, VT, 20);
                self.a.xtl2(false, 0, 21, dn);
                self.a.xtl2(true, 0, 20, b);
                self.a.mul_v(1, 21, 21, 20);
                self.a.addlp(true, 1, VT, VT);
                self.a.addlp(true, 1, 21, 21);
                self.a.sqxtn(1, false, dn, VT);
                self.a.sqxtn(1, true, dn, 21);
            }
            // ADDSUBPS/PD: the even lanes subtract, the odd ones add: one FADD with the even
            // lanes of the source negated (a - b and a + (-b) agree in results and flags but
            // for a NaN's sign: a NaN result takes the interpreter); DE then on the fast path.
            // One game ran 12 K ADDSUBPD a minute through the helper (10.27).
            Op::Vx(v @ (Vx::AddsubPs | Vx::AddsubPd)) => {
                let Some(dn) = dx else { return false };
                let dbl = v == Vx::AddsubPd;
                let b = self.xsrc(&src, 16, true, addr);
                self.addsub_mask(dbl, 20);
                self.a.veor(20, b, 20);
                self.a.fadd_v(dbl, VT, dn, 20);
                let c = self.a.nan_lanes(self.cfg.afp, dbl, 18, VT);
                let p = self.a.bcond_fwd(c);
                self.de_check(dbl, false, &[dn, b], false, false);
                self.a.vmov(dn, VT);
                self.slow_tail(addr, i, p);
            }
            Op::Pi(p @ (Pi::PackSs(_) | Pi::PackUs16)) => {
                let Some(dn) = dx else { return false };
                let b = self.xsrc(&src, 16, true, addr);
                let (size, us) = match p {
                    Pi::PackSs(4) => (1, false),
                    Pi::PackSs(_) => (0, false),
                    _ => (0, true),
                };
                if us {
                    self.a.sqxtun(size, false, VT, dn);
                    self.a.sqxtun(size, true, VT, b);
                } else {
                    self.a.sqxtn(size, false, VT, dn);
                    self.a.sqxtn(size, true, VT, b);
                }
                self.a.vmov(dn, VT);
            }
            // PEXTRW r32, xmm, imm / PINSRW xmm, r32/m16, imm
            Op::Pextrw => {
                let Operand::Xmm(sn) = src else { return false };
                self.a.umov_h(X16, sn as V, imm & 7);
                self.write(&d, 4, X16);
            }
            Op::Pinsrw => {
                let Some(dn) = dx else { return false };
                let v = self.read(&src, 2, X16);
                self.a.ins_h_gpr(dn, imm & 7, v);
            }
            // PSLLW/D/Q, PSRLW/D/Q, PSRAW/D xmm by xmm/m128: the count is the source's low
            // quadword (crate::interp::shift_lanes); clamped to the lane width (logical shifts
            // then give 0, arithmetic ones the sign) and taken by USHL/SSHL from each lane's
            // low byte (negated for right shifts). One benchmark's top helper form.
            Op::Pi(p @ (Pi::ShlV(w) | Pi::ShrV(w) | Pi::SarV(w))) => {
                let Some(dn) = dx else { return false };
                let b = self.xsrc(&src, 16, true, addr);
                let bits = w as u64 * 8;
                self.a.fmov_from_fp(true, X16, b);
                self.a.mov_imm(true, X17, bits);
                self.a.cmp(true, X16, X17);
                self.a.csel(true, X16, X17, X16, Cond::Hs);
                if !matches!(p, Pi::ShlV(_)) {
                    self.a.sub(true, X16, ZR, X16);
                }
                self.a.dup_16b(19, X16);
                self.a
                    .shl_reg_v(matches!(p, Pi::SarV(_)), w.trailing_zeros(), dn, dn, 19);
            }
            // Config::zero_idiom: PXOR/XORPS/XORPD/PANDN/PSUB*/PSUBS*/PCMPGT* of a register
            // with itself is a MOVI #0, no wait on the old value (legacy SSE: the upper half
            // stays; the VEX forms are avx.rs's)
            Op::Pi(Pi::Xor | Pi::AndN | Pi::Sub(_) | Pi::SubSat(..) | Pi::CmpGt(_))
                if self.cfg.zero_idiom && dx.is_some() && src == d =>
            {
                self.a.vzero(dx.expect("an XMM destination"));
            }
            Op::Pi(p) => {
                let Some(dn) = dx else { return false };
                let sz = |w: u8| w.trailing_zeros();
                let supported = matches!(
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
                );
                if !supported {
                    return false;
                }
                let b = self.xsrc(&src, 16, true, addr);
                let a = &mut self.a;
                match p {
                    Pi::Add(w) => a.vadd(sz(w), dn, dn, b),
                    Pi::Sub(w) => a.vsub(sz(w), dn, dn, b),
                    Pi::AddSat(w, true) => a.sqadd(sz(w), dn, dn, b),
                    Pi::AddSat(w, false) => a.uqadd(sz(w), dn, dn, b),
                    Pi::SubSat(w, true) => a.sqsub(sz(w), dn, dn, b),
                    Pi::SubSat(w, false) => a.uqsub(sz(w), dn, dn, b),
                    Pi::CmpEq(w) => a.cmeq(sz(w), dn, dn, b),
                    Pi::CmpGt(w) => a.cmgt(sz(w), dn, dn, b),
                    Pi::MulLo16 => a.vmul(1, dn, dn, b),
                    // PMULUDQ: the low dwords of both qwords, widened (33 M helper calls in
                    // an app's OpenSSL, 2026-10-20)
                    Pi::MulUdq => {
                        a.xtn_2s(VT, dn);
                        a.xtn_2s(20, b);
                        a.umull_2d(dn, VT, 20);
                    }
                    Pi::MinU8 => a.umin(0, dn, dn, b),
                    Pi::MaxU8 => a.umax(0, dn, dn, b),
                    Pi::MinS16 => a.smin(1, dn, dn, b),
                    Pi::MaxS16 => a.smax(1, dn, dn, b),
                    Pi::Avg(w) => a.urhadd(sz(w), dn, dn, b),
                    Pi::UnpackLo(w) => a.zip1(sz(w), dn, dn, b),
                    Pi::UnpackHi(w) => a.zip2(sz(w), dn, dn, b),
                    Pi::And => a.vand(dn, dn, b),
                    Pi::AndN => a.vbic(dn, b, dn),
                    Pi::Or => a.vorr(dn, dn, b),
                    _ => a.veor(dn, dn, b),
                }
            }
            Op::Unpcklps | Op::Unpckhps | Op::Unpcklpd | Op::Unpckhpd => {
                let Some(dn) = dx else { return false };
                let b = self.xsrc(&src, 16, true, addr);
                match i.op {
                    Op::Unpcklps => self.a.zip1(2, dn, dn, b),
                    Op::Unpckhps => self.a.zip2(2, dn, dn, b),
                    Op::Unpcklpd => self.a.zip1(3, dn, dn, b),
                    _ => self.a.zip2(3, dn, dn, b),
                }
            }
            Op::PshiftImm(kind, lane) => {
                let (Some(dn), Operand::Imm(n)) = (dx, src) else {
                    return false;
                };
                let n = n as u32;
                let bits = lane as u32 * 8;
                match kind {
                    0 | 2 if n >= bits => self.a.vzero(dn),
                    0 | 2 if n == 0 => {}
                    0 => self.a.ushr_v(lane, dn, dn, n),
                    2 => self.a.shl_v(lane, dn, dn, n),
                    1 => {
                        let n = n.min(bits - 1);
                        if n != 0 {
                            self.a.sshr_v(lane, dn, dn, n);
                        }
                    }
                    3 | 4 if n >= 16 => self.a.vzero(dn),
                    3 | 4 if n == 0 => {}
                    3 => {
                        self.a.vzero(VT);
                        self.a.ext(dn, dn, VT, n);
                    }
                    _ => {
                        self.a.vzero(VT);
                        self.a.ext(dn, VT, dn, 16 - n);
                    }
                }
            }
            Op::Pshuflw | Op::Pshufhw => {
                let Some(dn) = dx else { return false };
                let b = self.xsrc(&src, 16, true, addr);
                let base = if i.op == Op::Pshufhw { 4 } else { 0 };
                self.a.vmov(VT, b);
                for k in 0..4 {
                    self.a
                        .ins(2, VT, base + k, b, base + ((imm >> (2 * k)) & 3));
                }
                self.a.vmov(dn, VT);
            }
            // MASKMOVDQU (Config::maskmov_inline, x86-emulator.md 10.54): only the selected bytes
            // are stored (a load-blend-store would write the others back: a lost update when
            // another thread writes them, a fault where only unselected bytes lie). All 16
            // selected: one STR Q; else a byte loop from the lowest selected byte up. Within one
            // 4 KB page the first store faults before any byte is written, so the instruction
            // stays all or nothing and restartable (interp::masked_store); a destination that
            // crosses a page takes the helper. Plain stores under every TSO mode: x86 orders a
            // non-temporal store with nothing but fences, so program order is one of its orders.
            Op::Maskmovdqu if self.cfg.maskmov_inline => {
                let (Some(dn), Operand::Xmm(mn), Operand::Mem(m)) = (dx, src, third) else {
                    return false;
                };
                if m.seg != Seg::None {
                    return false;
                }
                // T0 = one bit per byte of the mask (PMOVMSKB's sequence)
                self.a.cmlt0_16b(VT, mn as V);
                self.a.vldr(16, VB, TBL, data::PMOVMSK);
                self.a.vand(VT, VT, VB);
                self.a.ext(VB, VT, VT, 8);
                self.a.zip1(0, VT, VT, VB);
                self.a.addv_h(VT, VT);
                self.a.umov_h0(T0, VT);
                let none = self.a.cbz_fwd(false, false, T0);
                let (b, off) = self.mem_addr(&m);
                let b = self.fold(b, off);
                assert!(self.a.and_imm(false, T1, b, 0xfff));
                self.a.cmp_imm(false, T1, 0x1000 - 16);
                let cross = self.a.bcond_fwd(Cond::Hi);
                self.a.add_imm(false, T1, T0, 1);
                let partial = self.a.tbz_fwd(false, T1, 16);
                self.a.vstur(16, dn, b, 0);
                let full = self.a.bcond_fwd(Cond::Al);
                let top = self.a.pos();
                self.a.fix_any(partial, top);
                self.a.rbit(false, T1, T0);
                self.a.clz(false, T1, T1);
                self.a.dup_16b(VT, T1);
                self.a.tbl1(VT, dn, VT);
                self.a.fmov_from_fp(false, T2, VT);
                self.a.str_reg(1, T2, b, T1, false);
                self.a.sub_imm(false, T2, T0, 1);
                self.a.and(false, T0, T0, T2);
                let back = self.a.cbz_fwd(false, true, T0);
                self.a.fix_bcond(back, top);
                let looped = self.a.bcond_fwd(Cond::Al);
                let here = self.a.pos();
                self.a.fix_bcond(cross, here);
                self.helper_inst(addr, i);
                let here = self.a.pos();
                for p in [none, full, looped] {
                    self.a.fix_any(p, here);
                }
                self.nzcv = None;
            }
            Op::Pmovmskb => {
                let (Operand::Gpr { num, .. }, Operand::Xmm(sn)) = (d, src) else {
                    return false;
                };
                // sign bits -> one bit per byte (k % 8), pair the halves, add across 8 halfwords
                self.a.cmlt0_16b(VT, sn as V);
                self.a.vldr(16, VB, TBL, data::PMOVMSK);
                self.a.vand(VT, VT, VB);
                self.a.ext(VB, VT, VT, 8);
                self.a.zip1(0, VT, VT, VB);
                self.a.addv_h(VT, VT);
                self.a.umov_h0(gp(num), VT);
            }
            // PSHUFB: TBL returns 0 for indices >= 16, so keep bit 7 and the low nibble
            Op::Vx(Vx::Pshufb) => {
                let Some(dn) = dx else { return false };
                let b = self.xsrc(&src, 16, true, addr);
                self.a.movi_16b(VT, 0x8f);
                self.a.vand(VT, b, VT);
                self.a.tbl1(VT, dn, VT);
                self.a.vmov(dn, VT);
            }
            // PCLMULQDQ: the carry-less product of the destination's qword imm[0] and the
            // source's qword imm[4] (PMULL takes both low doublewords, PMULL2 both high ones; a
            // mixed selector first swaps the halves of one operand with EXT #8). CRC
            // folding uses it; without FEAT_PMULL: the helper.
            Op::Vx(Vx::Pclmulqdq) => {
                let Some(dn) = dx else { return false };
                if !super::has_pmull() {
                    return false;
                }
                let b = self.xsrc(&src, 16, true, addr);
                match (imm & 1, (imm >> 4) & 1) {
                    (0, 0) => self.a.pmull_1q(false, VT, dn, b),
                    (1, 1) => self.a.pmull_1q(true, VT, dn, b),
                    (1, _) => {
                        self.a.ext(20, dn, dn, 8);
                        self.a.pmull_1q(false, VT, 20, b);
                    }
                    _ => {
                        self.a.ext(20, b, b, 8);
                        self.a.pmull_1q(false, VT, dn, 20);
                    }
                }
                self.a.vmov(dn, VT);
            }
            // AES rounds: AESE/AESD XOR their operands before ShiftRows/SubBytes, so AESE of
            // zero and the state is x86's bare round (no key); MixColumns (AESMC/AESIMC), then
            // the x86 round key's XOR. The source is read before the destination is written
            // (aesenc %xmm0,%xmm0).
            // (without FEAT_AES: the helper)
            Op::Vx(v @ (Vx::Aesenc | Vx::Aesenclast | Vx::Aesdec | Vx::Aesdeclast)) => {
                let Some(dn) = dx else { return false };
                if !super::has_aes() {
                    return false;
                }
                let b = self.xsrc(&src, 16, true, addr);
                self.a.vzero(VT);
                match v {
                    Vx::Aesenc | Vx::Aesenclast => self.a.aese(VT, dn),
                    _ => self.a.aesd(VT, dn),
                }
                match v {
                    Vx::Aesenc => self.a.aesmc(VT, VT),
                    Vx::Aesdec => self.a.aesimc(VT, VT),
                    _ => {}
                }
                self.a.veor(dn, VT, b);
            }
            Op::Vx(Vx::Aesimc) => {
                let Some(dn) = dx else { return false };
                if !super::has_aes() {
                    return false;
                }
                let b = self.xsrc(&src, 16, true, addr);
                self.a.aesimc(dn, b);
            }
            // AESKEYGENASSIST: AESE (zero) gives S(src) in ShiftRows order; TBL picks the
            // SubWord/RotWord bytes of dwords 1 and 3 (indices built in VB: the data area's
            // bytes below data::TABLE are all host slots); the round constant goes into dwords 1, 3
            Op::Vx(Vx::Aeskeygenassist) => {
                let Some(dn) = dx else { return false };
                if !super::has_aes() {
                    return false;
                }
                let b = self.xsrc(&src, 16, true, addr);
                self.a.vzero(VT);
                self.a.aese(VT, b);
                let k = crate::interp::aes::KEYGEN_TBL;
                let half = |i: usize| u64::from_le_bytes(k[i..i + 8].try_into().unwrap());
                self.a.mov_imm(true, X16, half(0));
                self.a.mov_imm(true, X17, half(8));
                self.a.fmov_to_fp(true, VB, X16);
                self.a.ins_d1_gpr(VB, X17);
                self.a.tbl1(VT, VT, VB);
                if imm & 0xff != 0 {
                    self.a.mov_imm(true, X16, u64::from(imm & 0xff) << 32);
                    self.a.dup_gpr(true, VB, X16);
                    self.a.veor(dn, VT, VB);
                } else {
                    self.a.vmov(dn, VT);
                }
            }
            // PALIGNR: bytes (dest:src) >> imm * 8; EXT takes (vm:vn)
            Op::Vx(Vx::Palignr) => {
                let Some(dn) = dx else { return false };
                let b = self.xsrc(&src, 16, true, addr);
                match imm {
                    0..16 => {
                        self.a.ext(VT, b, dn, imm);
                        self.a.vmov(dn, VT);
                    }
                    16 => {}
                    17..32 => {
                        self.a.vzero(VB);
                        self.a.ext(dn, dn, VB, imm - 16);
                    }
                    _ => self.a.vzero(dn),
                }
            }
            // SSE3 duplicating moves (common in 3D math): lane inserts, no helper
            Op::Vx(v @ (Vx::Movddup | Vx::Movsldup | Vx::Movshdup)) => {
                let Some(dn) = dx else { return false };
                let b = self.xsrc(&src, if v == Vx::Movddup { 8 } else { 16 }, true, addr);
                match v {
                    Vx::Movddup => {
                        self.a.ins(8, VT, 0, b, 0);
                        self.a.ins(8, VT, 1, b, 0);
                    }
                    _ => {
                        let s = if v == Vx::Movsldup { 0 } else { 1 };
                        for k in 0..4 {
                            self.a.ins(4, VT, k, b, (k & 2) + s);
                        }
                    }
                }
                self.a.vmov(dn, VT);
            }
            Op::Vx(Vx::Lddqu) => match (d, src) {
                (Operand::Xmm(dn), Operand::Mem(m)) => self.vld(16, dn as V, &m, false, addr),
                _ => return false,
            },
            // HADDPS/PD (FADDP), HSUBPS/PD (UZP1/UZP2, FSUB). A NaN result (x86's NaN order
            // differs) takes the interpreter; DE then on the fast path, where no input is a
            // NaN and every input lane is an operand. One game ran 30 M HADDPD per 100 s
            // through the helper.
            Op::Vx(v @ (Vx::HaddPs | Vx::HaddPd | Vx::HsubPs | Vx::HsubPd)) => {
                let Some(dn) = dx else { return false };
                let dbl = matches!(v, Vx::HaddPd | Vx::HsubPd);
                let b = self.xsrc(&src, 16, true, addr);
                if matches!(v, Vx::HaddPs | Vx::HaddPd) {
                    self.a.faddp_v(dbl, VT, dn, b);
                } else {
                    let sz = if dbl { 3 } else { 2 };
                    self.a.uzp1(sz, 20, dn, b);
                    self.a.uzp2(sz, 21, dn, b);
                    self.a.fsub_v(dbl, VT, 20, 21);
                }
                let c = self.a.nan_lanes(self.cfg.afp, dbl, 18, VT);
                let p = self.a.bcond_fwd(c);
                self.de_check(dbl, false, &[dn, b], false, false);
                self.a.vmov(dn, VT);
                self.slow_tail(addr, i, p);
            }
            // CRC32 r32/r64, r/m8/16/32/64: the host's CRC32C (the same polynomial, reflected,
            // as interp::sse4's crc32c); the result is 32 bits, zero-extended (a renderer: 78 M
            // CRC32 r64 through the helper)
            Op::Crc32 => {
                let Operand::Gpr { num, .. } = d else {
                    return false;
                };
                let v = self.read(&src, i.size, X16);
                self.a.crc32c(i.size, gp(num), gp(num), v);
            }
            // PSIGNB/W/D: the destination's lanes negated where the source's are negative,
            // zeroed where they are zero (one game's VPSIGNW ymm: 1.4 M per minute)
            Op::Vx(v @ (Vx::Psignb | Vx::Psignw | Vx::Psignd)) => {
                let Some(dn) = dx else { return false };
                let sz = match v {
                    Vx::Psignb => 0,
                    Vx::Psignw => 1,
                    _ => 2,
                };
                let b = self.xsrc(&src, 16, true, addr);
                self.a.cmlt0_v(sz, 20, b);
                self.a.cmeq0_v(sz, 21, b);
                self.a.neg_v(sz, VT, dn);
                self.a.bif(VT, dn, 20);
                self.a.vbic(dn, VT, 21);
            }
            // Config::native_forms (x86-emulator.md 10.47, XC1 lever (c)):
            // PHADDW/D (ADDP: the destination's pairs, then the source's, wrapping),
            // PHSUBW/D, PHADDSW, PHSUBSW (the even and odd lanes of both by UZP1/UZP2, then SUB,
            // SQADD or SQSUB)
            Op::Vx(
                v @ (Vx::Phaddw | Vx::Phaddd | Vx::Phaddsw | Vx::Phsubw | Vx::Phsubd | Vx::Phsubsw),
            ) if self.cfg.native_forms => {
                let Some(dn) = dx else { return false };
                let sz = if matches!(v, Vx::Phaddd | Vx::Phsubd) {
                    2
                } else {
                    1
                };
                let b = self.xsrc(&src, 16, true, addr);
                if matches!(v, Vx::Phaddw | Vx::Phaddd) {
                    self.a.addp(sz, dn, dn, b);
                } else {
                    self.a.uzp1(sz, 20, dn, b);
                    self.a.uzp2(sz, 21, dn, b);
                    match v {
                        Vx::Phaddsw => self.a.sqadd(sz, dn, 20, 21),
                        Vx::Phsubsw => self.a.sqsub(sz, dn, 20, 21),
                        _ => self.a.vsub(sz, dn, 20, 21),
                    }
                }
            }
            // PABSB/W/D (ABS: the most negative value stays itself, as on x86)
            Op::Vx(v @ (Vx::Pabsb | Vx::Pabsw | Vx::Pabsd)) if self.cfg.native_forms => {
                let Some(dn) = dx else { return false };
                let sz = match v {
                    Vx::Pabsb => 0,
                    Vx::Pabsw => 1,
                    _ => 2,
                };
                let b = self.xsrc(&src, 16, true, addr);
                self.a.abs_v(sz, dn, b);
            }
            // PMULHRSW: the 32-bit products (SMULL/SMULL2), then (p + 2^14) >> 15 truncated to
            // 16 bits (RSHRN/RSHRN2 #15), which is x86's ((p >> 14) + 1) >> 1, wrap of
            // -32768 * -32768 to -32768 included (SQRDMULH would saturate it)
            Op::Vx(Vx::Pmulhrsw) if self.cfg.native_forms => {
                let Some(dn) = dx else { return false };
                let b = self.xsrc(&src, 16, true, addr);
                self.a.mull(true, false, 1, VT, dn, b);
                self.a.mull(true, true, 1, 20, dn, b);
                self.a.rshrn_h(false, dn, VT, 15);
                self.a.rshrn_h(true, dn, 20, 15);
            }
            // PHMINPOSUW (Config::avxq's AVXQ_FORMS): the smallest unsigned word (UMINV) and the
            // index of its first occurrence (the equal lanes as bytes, RBIT + CLZ: 8 * index)
            // in bits 16..18, the rest zero (FMOV from a W register)
            Op::Phminposuw if self.cfg.avxq & AVXQ_FORMS != 0 => {
                let Some(dn) = dx else { return false };
                let b = self.xsrc(&src, 16, true, addr);
                self.a.uminv_h(VT, b);
                self.a.dup_elem(1, 20, VT, 0);
                self.a.cmeq(1, 20, b, 20);
                self.a.xtn(0, 20, 20);
                self.a.fmov_from_fp(true, X16, 20);
                self.a.rbit(true, X16, X16);
                self.a.clz(true, X16, X16);
                self.a.umov_h0(X17, VT);
                self.a.orr_lsl(false, X17, X17, X16, 13);
                self.a.fmov_to_fp(false, dn, X17);
            }
            // DPPS/DPPD (Tr::dp); a NaN sum re-runs the instruction in the interpreter
            Op::Dp(dbl) if self.cfg.native_forms && !self.cfg.exact_de => {
                let Some(dn) = dx else { return false };
                let b = self.xsrc(&src, 16, true, addr);
                let p = self.dp(dbl, imm, VT, dn, b);
                self.a.vmov(dn, VT);
                self.slow_tail(addr, i, p);
            }
            // INSERTPS: one single (from a register lane, or the m32) into a lane, then the
            // zero mask.
            Op::Insertps => {
                let Some(dn) = dx else { return false };
                let (b, sel) = match src {
                    Operand::Xmm(n) => (n as V, imm >> 6 & 3),
                    Operand::Mem(m) => {
                        self.vld(4, VB, &m, false, addr);
                        (VB, 0)
                    }
                    _ => return false,
                };
                if imm & 15 == 15 {
                    self.a.vzero(dn);
                } else {
                    self.a.ins(4, dn, imm >> 4 & 3, b, sel);
                    for k in 0..4 {
                        if imm >> k & 1 != 0 {
                            self.a.ins_gpr(4, dn, k, ZR);
                        }
                    }
                }
            }
            // EXTRACTPS / PEXTRB/W/D/Q r/m, xmm, imm8 (a register destination zero-extended)
            Op::Extractps | Op::Pextr(_) => {
                let Operand::Xmm(sn) = src else { return false };
                let w = if let Op::Pextr(w) = i.op { w } else { 4 };
                self.a.umov(w, X16, sn as V, imm);
                let size = match d {
                    Operand::Gpr { size, .. } => size,
                    _ => w,
                };
                self.write(&d, size, X16);
            }
            // PINSRB/D/Q xmm, r/m, imm8
            Op::Pinsr(w) => {
                let Some(dn) = dx else { return false };
                let size = match src {
                    Operand::Gpr { size, .. } => size,
                    _ => w,
                };
                let v = self.read(&src, size, X16);
                self.a.ins_gpr(w, dn, imm, v);
            }
            // PMOVSX/PMOVZX: widened in steps (SXTL/UXTL), the source bytes loaded unaligned
            Op::Pmovx { signed, from, to } => {
                let Some(dn) = dx else { return false };
                let n = 16 * from / to;
                let b = match src {
                    Operand::Mem(m) if n == 2 => {
                        self.ld(2, X16, &m);
                        self.a.fmov_to_fp(false, VB, X16);
                        VB
                    }
                    _ => self.xsrc(&src, n, false, addr),
                };
                let f0 = from.trailing_zeros();
                let mut cur = b;
                for k in 0..(to / from).trailing_zeros() {
                    self.a.xtl(signed, f0 + k, dn, cur);
                    cur = dn;
                }
            }
            // SSE4.1 packed integer lane operations
            Op::P4(p) if !matches!(p, P4::ShlE(_) | P4::ShrE(_) | P4::SarE(_)) => {
                let Some(dn) = dx else { return false };
                let b = self.xsrc(&src, 16, true, addr);
                let sz = |w: u8| w.trailing_zeros();
                let a = &mut self.a;
                match p {
                    P4::MinS(w) => a.smin(sz(w), dn, dn, b),
                    P4::MaxS(w) => a.smax(sz(w), dn, dn, b),
                    P4::MinU(w) => a.umin(sz(w), dn, dn, b),
                    P4::MaxU(w) => a.umax(sz(w), dn, dn, b),
                    P4::MulLo32 => a.vmul(2, dn, dn, b),
                    P4::MulDq => {
                        a.xtn_2s(VT, dn);
                        a.xtn_2s(20, b);
                        a.mull(true, false, 2, dn, VT, 20);
                    }
                    P4::CmpEq64 => a.cmeq(3, dn, dn, b),
                    P4::CmpGt64 => a.cmgt(3, dn, dn, b),
                    _ => {
                        // PACKUSDW
                        a.sqxtun(1, false, VT, dn);
                        a.sqxtun(1, true, VT, b);
                        a.vmov(dn, VT);
                    }
                }
            }
            // BLENDPS/PD, PBLENDW by the immediate; PBLENDVB/BLENDVPS/PD by XMM0's sign bits
            Op::Blend(e) => {
                let Some(dn) = dx else { return false };
                let b = self.xsrc(&src, 16, true, addr);
                if b != dn && self.cfg.blend_mask {
                    // Config::blend_mask: a byte mask both halves of which are the same is one
                    // MOVI (off dn's dependency chain), then one BIT
                    let lanes = (0..16 / e as u32).filter(|k| imm >> k & 1 != 0).count();
                    let bytes = (0..16u32)
                        .filter(|&j| imm >> (j / e as u32) & 1 != 0)
                        .fold(0u32, |m, j| m | 1 << j);
                    if lanes >= 2 && bytes & 0xff == bytes >> 8 {
                        self.a.movi_mask_2d(VT, bytes & 0xff);
                        self.a.bit(dn, b, VT);
                        return true;
                    }
                }
                if b != dn {
                    for k in 0..16 / e as u32 {
                        if imm >> k & 1 != 0 {
                            self.a.ins(e, dn, k, b, k);
                        }
                    }
                }
            }
            Op::Blendv(e) => {
                let Some(dn) = dx else { return false };
                let b = self.xsrc(&src, 16, true, addr);
                self.a.sshr_v(e, VT, 0, e as u32 * 8 - 1);
                self.a.bsl(VT, b, dn);
                self.a.vmov(dn, VT);
            }
            Op::Pshufd => {
                let Some(dn) = dx else { return false };
                let b = self.xsrc(&src, 16, true, addr);
                if matches!(imm, 0x00 | 0x55 | 0xaa | 0xff) {
                    // broadcast of one dword (the common "splat" idiom)
                    self.a.dup_s(dn, b, imm & 3);
                    return true;
                }
                if self.cfg.simd_lower && self.shuffle1(dn, b, imm) {
                    return true;
                }
                if self.cfg.shuf_single {
                    self.a.lanes4(dn, b, imm, VT);
                    return true;
                }
                for k in 0..4 {
                    self.a.ins(4, VT, k, b, (imm >> (2 * k)) & 3);
                }
                self.a.vmov(dn, VT);
            }
            Op::Shufps => {
                let Some(dn) = dx else { return false };
                let b = self.xsrc(&src, 16, true, addr);
                // Config::shuf_single: DN is B or holds a copy of it: a permute of B alone
                let single = self.cfg.shuf_single
                    && matches!(src, Operand::Xmm(_))
                    && (b == dn || self.xeq_same(dn, b));
                // Config::simd_lower: one permute for the immediates that are one (SHUFPS takes
                // its low half from dn and its high half from b; no TRN form exists)
                if self.cfg.simd_lower {
                    let one = match imm {
                        0x44 => Some((Perm::Zip1, 3)),
                        0xee => Some((Perm::Zip2, 3)),
                        0x88 => Some((Perm::Uzp1, 2)),
                        0xdd => Some((Perm::Uzp2, 2)),
                        _ => None,
                    };
                    if let Some((p, sz)) = one {
                        self.a.perm(p, sz, dn, dn, b);
                        return true;
                    }
                    match imm {
                        0x4e => {
                            self.a.ext(dn, dn, b, 8);
                            return true;
                        }
                        0xe4 => {
                            self.a.ins(8, dn, 1, b, 1);
                            return true;
                        }
                        _ if (b == dn || single) && self.shuffle1(dn, b, imm) => return true,
                        _ => {}
                    }
                }
                if single {
                    self.a.lanes4(dn, b, imm, VT);
                    return true;
                }
                if self.cfg.shuf_two && Asm::shuf2_cost(imm).is_some() {
                    self.a.shuf2(dn, b, imm, VT, VB);
                    return true;
                }
                self.a.ins(4, VT, 0, dn, imm & 3);
                self.a.ins(4, VT, 1, dn, (imm >> 2) & 3);
                self.a.ins(4, VT, 2, b, (imm >> 4) & 3);
                self.a.ins(4, VT, 3, b, (imm >> 6) & 3);
                self.a.vmov(dn, VT);
            }
            // CMPPS / CMPPD (packed; the scalar forms stay in the interpreter): FCMEQ raises
            // IOC only for SNaNs and FCMGT/FCMGE for any NaN, as x86's quiet (EQ, NEQ, ORD,
            // UNORD) and signalling (LT, LE, NLT, NLE) predicates raise IE (one game ran
            // 0.5 M CMPPS per second through the helper)
            // CMPSS / CMPSD: lane 0 only (the other lanes' NaNs raise nothing), the rest kept
            Op::Cmpf(ty) if matches!(ty, FpTy::Ss | FpTy::Sd) && !matches!(imm & 7, 3 | 7) => {
                let Some(dn) = dx else { return false };
                let dbl = ty == FpTy::Sd;
                let esz = if dbl { 8 } else { 4 };
                let b = self.xsrc(&src, esz, false, addr);
                self.de_check(dbl, true, &[dn, b], false, false);
                match imm & 7 {
                    0 | 4 => self.a.fcmeq_s(dbl, VT, dn, b),
                    1 | 5 => self.a.fcmgt_s(dbl, VT, b, dn),
                    _ => self.a.fcmge_s(dbl, VT, b, dn),
                }
                if matches!(imm & 7, 4..=6) {
                    self.a.vnot(VT, VT);
                }
                self.a.ins(esz, dn, 0, VT, 0);
            }
            // CMPSS / CMPSD UNORD (3) / ORD (7): quiet compares (IE for an SNaN only, from
            // FCMEQ), DE for a denormal operand unless the other is a NaN (SDM vol. 1 4.9.2;
            // Rosetta raises DE there too, an oracle exception)
            Op::Cmpf(ty) if matches!(ty, FpTy::Ss | FpTy::Sd) => {
                let Some(dn) = dx else { return false };
                let dbl = ty == FpTy::Sd;
                let esz = if dbl { 8 } else { 4 };
                let b = self.xsrc(&src, esz, false, addr);
                self.de_check(dbl, true, &[dn, b], false, false);
                // ordered = both equal to themselves
                self.a.fcmeq_s(dbl, VT, dn, dn);
                self.a.fcmeq_s(dbl, 20, b, b);
                self.a.vand(VT, VT, 20);
                if imm & 7 == 3 {
                    self.a.vnot(VT, VT);
                }
                self.a.ins(esz, dn, 0, VT, 0);
            }
            // CVTDQ2PS: rounded by FPCR, which holds MXCSR.RC (jit::fpcr_stub, x86-emulator.md
            // 10.15; the interpreter agrees), PE
            // from the host FPSR
            Op::Cvtdq2ps => {
                let Some(dn) = dx else { return false };
                let b = self.xsrc(&src, 16, true, addr);
                self.a.scvtf_4s(dn, b);
            }
            Op::Cmpf(ty) if matches!(ty, FpTy::Ps | FpTy::Pd) && !matches!(imm & 7, 3 | 7) => {
                let Some(dn) = dx else { return false };
                let dbl = ty == FpTy::Pd;
                let b = self.xsrc(&src, 16, true, addr);
                self.de_check(dbl, false, &[dn, b], false, false);
                match imm & 7 {
                    0 | 4 => self.a.fcmeq_v(dbl, VT, dn, b),
                    1 | 5 => self.a.fcmgt_v(dbl, VT, b, dn),
                    _ => self.a.fcmge_v(dbl, VT, b, dn),
                }
                if matches!(imm & 7, 4..=6) {
                    self.a.vnot(VT, VT);
                }
                self.a.vmov(dn, VT);
            }
            // Config::simd_lower: CMPPS / CMPPD UNORD (3) / ORD (7), as CMPSS's in every lane
            // (a game's main thread spent 2.6 % in the helper's CMPPS lanes)
            Op::Cmpf(ty) if self.cfg.simd_lower && matches!(ty, FpTy::Ps | FpTy::Pd) => {
                let Some(dn) = dx else { return false };
                let dbl = ty == FpTy::Pd;
                let b = self.xsrc(&src, 16, true, addr);
                self.de_check(dbl, false, &[dn, b], false, false);
                self.a.fcmeq_v(dbl, VT, dn, dn);
                self.a.fcmeq_v(dbl, 20, b, b);
                self.a.vand(VT, VT, 20);
                if imm & 7 == 3 {
                    self.a.vnot(VT, VT);
                }
                self.a.vmov(dn, VT);
            }
            // MOVMSKPS / MOVMSKPD: the lanes' sign bits into a GPR
            Op::Movmsk(dbl) => {
                let Operand::Xmm(s) = src else { return false };
                let s = s as V;
                if self.cfg.simd_lower && !dbl {
                    // Config::simd_lower: the sign bits, lane 1's next to lane 0's and lane 3's
                    // next to lane 2's (USRA in each doubleword), narrowed, then the halves joined
                    self.a.ushr_v(4, VT, s, 31);
                    self.a.usra_2d(VT, VT, 31);
                    self.a.xtn(2, VT, VT);
                    self.a.fmov_from_fp(true, X16, VT);
                    self.a.orr_lsr(true, X16, X16, X16, 30);
                    self.a.and_imm(false, X16, X16, 15);
                    self.write(&d, 4, X16);
                    return true;
                }
                self.a
                    .ushr_v(if dbl { 8 } else { 4 }, VT, s, if dbl { 63 } else { 31 });
                self.a.fmov_from_fp(true, X16, VT);
                self.a.ext(VT, VT, VT, 8);
                self.a.fmov_from_fp(true, X17, VT);
                if dbl {
                    self.a.orr_lsl(true, X16, X16, X17, 1);
                } else {
                    // x16 = lane0 | lane1 << 32, x17 = lane2 | lane3 << 32
                    self.a.lsr_imm(true, T0, X16, 31);
                    self.a.orr(true, X16, X16, T0);
                    self.a.lsr_imm(true, T0, X17, 31);
                    self.a.orr(true, X17, X17, T0);
                    self.a.and_imm(false, X16, X16, 3);
                    self.a.and_imm(false, X17, X17, 3);
                    self.a.orr_lsl(true, X16, X16, X17, 2);
                }
                self.write(&d, 4, X16);
            }
            Op::Shufpd => {
                let Some(dn) = dx else { return false };
                let b = self.xsrc(&src, 16, true, addr);
                // Config::simd_lower: [dn0 b0] ZIP1, [dn1 b0] EXT, [dn0 b1] INS, [dn1 b1] ZIP2
                if self.cfg.simd_lower {
                    match imm & 3 {
                        0 => self.a.perm(Perm::Zip1, 3, dn, dn, b),
                        1 => self.a.ext(dn, dn, b, 8),
                        2 => self.a.ins(8, dn, 1, b, 1),
                        _ => self.a.perm(Perm::Zip2, 3, dn, dn, b),
                    }
                    return true;
                }
                self.a.ins(8, VT, 0, dn, imm & 1);
                self.a.ins(8, VT, 1, b, (imm >> 1) & 1);
                self.a.vmov(dn, VT);
            }
            Op::Fp(op, ty) => {
                let Some(dn) = dx else { return false };
                let a = self.lane_a.take().unwrap_or(dn);
                if matches!(op, FpOp::Rcp | FpOp::Rsqrt) {
                    let rsqrt = op == FpOp::Rsqrt;
                    if ty == FpTy::Ss {
                        let b = self.xsrc(&src, 4, false, addr);
                        self.rcp_rsqrt_ss(dn, b, rsqrt, 0);
                    } else {
                        let b = self.xsrc(&src, 16, true, addr);
                        self.rcp_rsqrt_ps(dn, b, rsqrt);
                    }
                    return true;
                }
                let dbl = matches!(ty, FpTy::Pd | FpTy::Sd);
                let scalar = matches!(ty, FpTy::Ss | FpTy::Sd);
                let esz = if dbl { 8 } else { 4 };
                let b = self.xsrc(&src, if scalar { esz } else { 16 }, !scalar, addr);
                if op == FpOp::Sqrt {
                    self.de_check(dbl, scalar, &[b], true, false);
                } else {
                    self.de_check(dbl, scalar, &[a, b], false, op == FpOp::Div);
                }
                // Config::afp (FPCR.AH and NEP): the scalar form straight into the destination,
                // whose other lanes NEP keeps (a two-operand one's from Vn, the first source:
                // VEX's vvvv; SQRT's from Vd, so not for VEX), and x86's NaN results without a
                // screen (AH)
                if self.cfg.afp
                    && scalar
                    && match op {
                        FpOp::Add | FpOp::Sub | FpOp::Mul | FpOp::Div => true,
                        FpOp::Sqrt => a == dn,
                        _ => false,
                    }
                {
                    let x = &mut self.a;
                    match op {
                        FpOp::Add => x.fadd_s(dbl, dn, a, b),
                        FpOp::Sub => x.fsub_s(dbl, dn, a, b),
                        FpOp::Mul => x.fmul_s(dbl, dn, a, b),
                        FpOp::Div => x.fdiv_s(dbl, dn, a, b),
                        _ => x.fsqrt_s(dbl, dn, b),
                    }
                    return true;
                }
                match op {
                    FpOp::Add | FpOp::Sub | FpOp::Mul | FpOp::Div => {
                        let x = &mut self.a;
                        match (op, scalar) {
                            (FpOp::Add, false) => x.fadd_v(dbl, VT, a, b),
                            (FpOp::Sub, false) => x.fsub_v(dbl, VT, a, b),
                            (FpOp::Mul, false) => x.fmul_v(dbl, VT, a, b),
                            (FpOp::Div, false) => x.fdiv_v(dbl, VT, a, b),
                            (FpOp::Add, true) => x.fadd_s(dbl, VT, a, b),
                            (FpOp::Sub, true) => x.fsub_s(dbl, VT, a, b),
                            (FpOp::Mul, true) => x.fmul_s(dbl, VT, a, b),
                            _ => x.fdiv_s(dbl, VT, a, b),
                        }
                        if self.cfg.exact_nan {
                            self.nan_check(dbl, scalar, Some(a), b);
                        }
                    }
                    FpOp::Sqrt => {
                        if scalar {
                            self.a.fsqrt_s(dbl, VT, b);
                        } else {
                            self.a.fsqrt_v(dbl, VT, b);
                        }
                        if self.cfg.exact_nan {
                            self.nan_check(dbl, scalar, None, b);
                        }
                    }
                    // the scalar forms compare lane 0 only: the others' NaNs must not raise
                    // MXCSR.IE (FCMGT signals on NaNs, as x86 MIN/MAX do)
                    FpOp::Min if scalar => {
                        self.a.fcmgt_s(dbl, VT, b, a);
                        self.a.bsl(VT, a, b);
                    }
                    FpOp::Max if scalar => {
                        self.a.fcmgt_s(dbl, VT, a, b);
                        self.a.bsl(VT, a, b);
                    }
                    FpOp::Min => {
                        self.a.fcmgt_v(dbl, VT, b, a);
                        self.a.bsl(VT, a, b);
                    }
                    FpOp::Max => {
                        self.a.fcmgt_v(dbl, VT, a, b);
                        self.a.bsl(VT, a, b);
                    }
                    FpOp::Rcp | FpOp::Rsqrt => unreachable!(),
                }
                if scalar {
                    self.a.ins(esz, dn, 0, VT, 0);
                } else {
                    self.a.vmov(dn, VT);
                }
            }
            Op::Cvtf2si(dbl, trunc) if i.size >= 4 => {
                let Operand::Gpr { num, .. } = d else {
                    return false;
                };
                let b = self.xsrc(&src, if dbl { 8 } else { 4 }, false, addr);
                let sf = i.size == 8;
                if self.cfg.simd_lower && super::has_frintts() {
                    // Config::simd_lower: FRINT32/64 (Z, or X by MXCSR.RC, which FPCR holds)
                    // gives x86's indefinite with IOC for NaN and out of range and IXC for an
                    // inexact value in range; the FCVTZS after it is exact
                    self.a.frint_ts(sf, !trunc, dbl, false, VT, b);
                    if sf {
                        self.a.fcvt_i64(true, dbl, gp(num), VT);
                    } else {
                        self.a.fcvt_i32(true, dbl, gp(num), VT);
                    }
                    return true;
                }
                let rc = (!trunc).then(|| self.rc_not_nearest());
                self.f2i(trunc, dbl, sf, X16, b);
                self.a.mov(sf, gp(num), X16);
                if let Some(p) = rc {
                    self.slow_tail(addr, i, p);
                }
            }
            // ROUNDPS/PD/SS/SD: FRINTN/M/P/Z per lane by imm8[1:0], which raise no IXC and
            // quiet an SNaN with IOC = IE keeping its payload (FPCR.DN is clear), as
            // crate::interp::sse4's round32/64. imm8 bit 3 clear reports PE: an FRINTX of the
            // source first raises IXC exactly when a lane is no integer (whatever the rounding,
            // as the interpreter's `r != f`). imm8 bit 2 (MXCSR's RC): nearest natively, a
            // directed MXCSR.RC takes the interpreter. VROUNDSD
            // (games-steam.md) comes here through the VEX lanes.
            Op::Round(ty) => {
                let Some(dn) = dx else { return false };
                let scalar = matches!(ty, FpTy::Ss | FpTy::Sd);
                let dbl = matches!(ty, FpTy::Pd | FpTy::Sd);
                let esz = if dbl { 8 } else { 4 };
                let b = self.xsrc(&src, if scalar { esz } else { 16 }, !scalar, addr);
                let dynamic = imm & 4 != 0;
                let rc = dynamic.then(|| self.rc_not_nearest());
                let mode = if dynamic { 0 } else { (imm & 3) as u8 };
                if imm & 8 == 0 {
                    self.a.frintx(dbl, !scalar, VT, b);
                }
                if scalar {
                    self.a.frint(mode, dbl, false, VT, b);
                    self.a.ins(esz, dn, 0, VT, 0);
                } else {
                    self.a.frint(mode, dbl, true, dn, b);
                }
                if let Some(p) = rc {
                    self.slow_tail(addr, i, p);
                }
            }
            // CVTPS2DQ / CVTTPS2DQ: four lanes at once; NEON saturates (NaN -> 0) where x86
            // gives the integer indefinite 0x80000000 (IE): NaN lanes and INT_MAX saturation
            // (no float below 2^31 rounds to INT_MAX) become it. FCVTNS/FCVTZS raise IOC for
            // exactly x86's IE lanes and IXC for its PE ones. Non-truncating forms under a
            // directed MXCSR.RC take the interpreter. One game ran 1.8 M per
            // 100 s through the helper (docs/compat/games-steam.md).
            Op::Cvtps2dq(trunc) => {
                let Some(dn) = dx else { return false };
                let b = self.xsrc(&src, 16, true, addr);
                if self.cfg.simd_lower && super::has_frintts() {
                    // Config::simd_lower: FRINT32Z/X then an exact FCVTZS (Tr::sse's Cvtf2si)
                    self.a.frint_ts(false, !trunc, false, true, VT, b);
                    self.a.fcvt_4s(true, dn, VT);
                    return true;
                }
                let rc = (!trunc).then(|| self.rc_not_nearest());
                self.cvt_ps2dq(trunc, dn, b);
                if let Some(p) = rc {
                    self.slow_tail(addr, i, p);
                }
            }
            // CVTPD2DQ / CVTTPD2DQ: each double through a 32-bit scalar conversion (whose flags
            // are x86's, see Tr::f2i), the two results in the low quadword, the high one zero.
            // One x64 game ran 2.8 M per 100 s through the helper.
            Op::Cvtpd2dq(trunc) => {
                let Some(dn) = dx else { return false };
                let b = self.xsrc(&src, 16, true, addr);
                if self.cfg.simd_lower && super::has_frintts() {
                    // Config::simd_lower: FRINT32Z/X .2d, an exact FCVTZS .2d, XTN (the high
                    // quadword zeroed)
                    self.a.frint_ts(false, !trunc, true, true, VT, b);
                    self.a.fcvtzs_2d(VT, VT);
                    self.a.xtn(2, dn, VT);
                    return true;
                }
                let rc = (!trunc).then(|| self.rc_not_nearest());
                self.a.ins(8, 18, 0, b, 1);
                self.f2i(trunc, true, false, T1, b);
                self.f2i(trunc, true, false, T2, 18);
                self.a.orr_lsl(true, T1, T1, T2, 32);
                self.a.fmov_to_fp(true, dn, T1);
                if let Some(p) = rc {
                    self.slow_tail(addr, i, p);
                }
            }
            // CVTPS2PD: FCVTL widens the low two singles exactly (SNaNs quieted with the payload
            // kept, IOC = IE, as x86); DE for a denormal lane as CVTSS2SD. One game's
            // top fallback (19.9 M per 100 s).
            Op::Cvtps2pd => {
                let Some(dn) = dx else { return false };
                let b = self.xsrc(&src, 8, false, addr);
                if self.cfg.exact_de {
                    // only the two low lanes are operands
                    self.a.fmov_d(VT, b);
                    self.de_check(false, false, &[VT], false, false);
                }
                self.a.fcvtl_2d(dn, b);
            }
            // CVTPD2PS: FCVTN narrows both doubles rounded by FPCR, i.e. by MXCSR.RC, as the
            // interpreter (x86-emulator.md 10.15) (as CVTSD2SS: OE/UE/PE/IE
            // from the host FPSR, NaN payloads as x86) and zeroes the high quadword; DE for a
            // denormal lane. Two games ran 8.7 M and 3.7 M per run.
            Op::Cvtpd2ps => {
                let Some(dn) = dx else { return false };
                let b = self.xsrc(&src, 16, true, addr);
                self.de_check(true, false, &[b], false, false);
                self.a.fcvtn_2s(dn, b);
            }
            // PTEST xmm, xmm/m128 (an m128 aligned as legacy SSE's): Tr::ptest_flags
            Op::Ptest(0) => {
                let Some(dn) = dx else { return false };
                let b = self.xsrc(&src, 16, true, addr);
                self.ptest_flags(0, dn, b, None, live);
            }
            // CVTSS2SD / CVTSD2SS (lane 0; the rest kept): FCVT rounds by FPCR (MXCSR.RC, FZ for
            // FTZ/DAZ: x86-emulator.md 10.15) and
            // raises IE for an SNaN (quietened, payload kept as x86 does) and OE/UE/PE when
            // narrowing; DE for a denormal operand as the arithmetic does (coverage board:
            // two programs use them)
            Op::Cvtss2sd | Op::Cvtsd2ss => {
                let Some(dn) = dx else { return false };
                let widen = i.op == Op::Cvtss2sd;
                let b = self.xsrc(&src, if widen { 4 } else { 8 }, false, addr);
                self.de_check(!widen, true, &[b], false, false);
                if widen {
                    self.a.fcvt_ds(VT, b);
                    self.a.ins(8, dn, 0, VT, 0);
                } else {
                    self.a.fcvt_sd(VT, b);
                    self.a.ins(4, dn, 0, VT, 0);
                }
            }
            // CVTDQ2PD: two int32 to doubles (exact: no flags)
            Op::Cvtdq2pd => {
                let Some(dn) = dx else { return false };
                let b = self.xsrc(&src, 8, false, addr);
                if self.cfg.simd_lower {
                    // Config::simd_lower: SXTL to two int64, SCVTF .2d (exact)
                    self.a.xtl(true, 2, dn, b);
                    self.a.scvtf_2d(dn, dn);
                    return true;
                }
                self.a.fmov_from_fp(true, X16, b);
                self.a.sxt(X17, X16, 4);
                self.a.asr_imm(true, X16, X16, 32);
                self.a.scvtf(true, true, VT, X17);
                self.a.scvtf(true, true, VB, X16);
                self.a.ins(8, VT, 1, VB, 0);
                self.a.vmov(dn, VT);
            }
            // CLD / STD: DF lives in the state's RFLAGS word (with the lazy flags elsewhere)
            Op::Cld | Op::Std => {
                self.a.ldr_uoff(8, X16, ST, off::RFLAGS);
                if i.op == Op::Std {
                    self.a.orr_imm(true, X16, X16, fl::DF);
                } else {
                    self.a.and_imm(true, X16, X16, !fl::DF);
                }
                self.a.str_uoff(8, X16, ST, off::RFLAGS);
            }
            Op::Cvtsi2f(dbl) => {
                let Some(dn) = dx else { return false };
                let r = match src {
                    Operand::Gpr { num, .. } => gp(num),
                    Operand::Mem(m) => {
                        self.ld(i.size, X16, &m);
                        X16
                    }
                    _ => return false,
                };
                self.a.scvtf(i.size == 8, dbl, VT, r);
                self.a.ins(if dbl { 8 } else { 4 }, dn, 0, VT, 0);
            }
            Op::Pcmpstr(2) => return self.pcmpistri(addr, i, live),
            Op::Comi(dbl, signal) => {
                let Some(dn) = dx else { return false };
                let b = self.xsrc(&src, if dbl { 8 } else { 4 }, false, addr);
                self.de_check(dbl, true, &[dn, b], false, false);
                // FCMPE raises IOC for any NaN (COMIS), FCMP only for SNaNs (UCOMIS): MXCSR.IE
                if signal {
                    self.a.fcmpe_s(dbl, dn, b);
                } else {
                    self.a.fcmp_s(dbl, dn, b);
                }
                if live == 0 {
                    return true;
                }
                self.a.cset(true, X16, Cond::Lt);
                self.a.cset(true, X17, Cond::Vs);
                self.a.cset(true, T2, Cond::Eq);
                self.a.orr(true, T2, T2, X17);
                self.a.orr_lsl(true, X16, X16, X17, 2);
                self.a.orr_lsl(true, X16, X16, T2, 6);
                self.a.ldr_uoff(8, X17, ST, off::RFLAGS);
                self.a.mov_imm(true, T2, fl::ARITH);
                self.a.bic(true, X17, X17, T2);
                self.a.orr(true, X17, X17, X16);
                self.a.str_uoff(8, X17, ST, off::RFLAGS);
                self.a.movz(true, FOP, MATERIALIZED as u32, 0);
                self.fop_stale = false;
                self.known = Some((MATERIALIZED, 0));
            }
            _ => return false,
        }
        true
    }

    /// PCMPISTRI / VPCMPISTRI (VEX.128): every aggregation (imm8[3:2]: equal any, ranges,
    /// equal each, equal ordered) natively. As interp::sse4::pcmpstr (SDM vol. 2 4.1): the comparisons of every element
    /// pair at once, IntRes1 as a 64-bit mask (4 bits per byte element, 8 per word: SHRN #4
    /// of the compare's lanes), the validity of the elements from the first zero element of
    /// each operand. One benchmark ran 0.45 M a minute through the helper, another
    /// some hundred (x86-emulator.md 10.25). Scratch: VT, VB, v18..v23 (not the YMM pool).
    fn pcmpistri(&mut self, addr: u64, i: &Inst, live: u64) -> bool {
        let [d, src, third] = i.ops;
        let (Operand::Xmm(an), Operand::Imm(imm)) = (d, third) else {
            return false;
        };
        let imm = imm as u32;
        let agg = imm >> 2 & 3;
        let words = imm & 1 != 0;
        let signed = imm & 2 != 0;
        let sz = words as u32;
        // log2 of the mask bits per element; elements
        let shift = if words { 3 } else { 2 };
        let n: u32 = if words { 8 } else { 16 };
        let a = an as V;
        // b (memory: any alignment)
        let b = self.xsrc(&src, 16, false, addr);
        const ZA: V = 18;
        const ZB: V = 19;
        const ACC: V = 20;
        const T: V = 21;
        const U: V = 22;
        const AV: V = 23;
        // T0 = valid(a) as a mask, T1 = valid(b): the bits below the first zero element's
        // (all ones without one)
        self.a.cmeq0_v(sz, ZA, a);
        self.a.cmeq0_v(sz, ZB, b);
        self.a.shrn4_8b(ZA, ZA);
        self.a.shrn4_8b(ZB, ZB);
        self.a.fmov_from_fp(true, X16, ZA);
        self.a.fmov_from_fp(true, X17, ZB);
        for (v, z) in [(T0, X16), (T1, X17)] {
            self.a.sub(true, v, ZR, z);
            self.a.and(true, v, v, z);
            self.a.sub_imm(true, v, v, 1);
        }
        if agg == 3 {
            // equal ordered (a substring search, imm8 0x0c): IntRes1
            // lane i = AND over j of term j, where term j is true for j >= la (a's element j is
            // past its end) and for i + j >= n (beyond b), else b[i + j] valid and equal to
            // a[j]: the mask of b == a[j], b's validity applied, shifted down by j elements,
            // with the vacated top lanes set
            let bpe = 64 / n;
            self.a.mov_imm(true, T2, u64::MAX);
            for j in 0..n {
                let sh = j * bpe;
                self.a.dup_elem(sz, T, a, j);
                self.a.cmeq(sz, T, T, b);
                self.a.shrn4_8b(T, T);
                self.a.fmov_from_fp(true, X16, T);
                self.a.and(true, X16, X16, T1);
                if sh > 0 {
                    self.a.lsr_imm(true, X16, X16, sh);
                    assert!(self.a.orr_imm(true, X16, X16, !(u64::MAX >> sh)));
                }
                // all ones where j < la: else the term is true everywhere
                self.a.sbfx(true, X17, T0, sh, 1);
                self.a.orn(true, X16, X16, X17);
                self.a.and(true, T2, T2, X16);
            }
        } else if agg == 2 {
            // equal each: a[i] == b[i] where both are valid, true where neither is
            self.a.cmeq(sz, ACC, a, b);
            self.a.shrn4_8b(ACC, ACC);
            self.a.fmov_from_fp(true, T2, ACC);
            self.a.and(true, T2, T2, T0);
            self.a.and(true, T2, T2, T1);
            self.a.orr(true, AD, T0, T1);
            self.a.orn(true, AD, ZR, AD);
            self.a.orr(true, T2, T2, AD);
        } else {
            // a's invalid elements (from its first zero element on; for ranges, an odd last
            // one too) replaced by zero: a zero never equals a valid element of b, and a
            // range [0, 0] contains none, so only a's valid elements (pairs) can match.
            // AV = a with lanes >= la cleared, la = the valid count (X16 = trailing zeros
            // of the zero mask >> shift: n when there is no zero)
            self.a.rbit(true, X16, X16);
            self.a.clz(true, X16, X16);
            self.a.lsr_imm(true, X16, X16, shift);
            if agg == 1 {
                self.a.and_imm(true, X16, X16, !1);
            }
            self.a.dup_w(sz, U, X16);
            let idx: [u64; 2] = if words {
                [0x0003_0002_0001_0000, 0x0007_0006_0005_0004]
            } else {
                [0x0706_0504_0302_0100, 0x0f0e_0d0c_0b0a_0908]
            };
            self.a.mov_imm(true, X17, idx[0]);
            self.a.fmov_to_fp(true, T, X17);
            self.a.mov_imm(true, X17, idx[1]);
            self.a.ins_d1_gpr(T, X17);
            self.a.cmhi_v(sz, U, U, T);
            self.a.vand(AV, a, U);
            if agg == 0 {
                // equal any: OR over a's elements of b == a[j]
                self.a.vzero(ACC);
                for j in 0..n {
                    self.a.dup_elem(sz, T, AV, j);
                    self.a.cmeq(sz, T, T, b);
                    self.a.vorr(ACC, ACC, T);
                }
            } else {
                // ranges: in some [a[2k], a[2k+1]] = not (a[2k] > b or b > a[2k+1]) for
                // all k: ACC = AND over k of the "outside" lanes, then inverted
                self.a.movi_16b(ACC, 0xff);
                for k in 0..n / 2 {
                    self.a.dup_elem(sz, T, AV, 2 * k);
                    self.a.dup_elem(sz, U, AV, 2 * k + 1);
                    if signed {
                        self.a.cmgt(sz, T, T, b);
                        self.a.cmgt(sz, U, b, U);
                    } else {
                        self.a.cmhi_v(sz, T, T, b);
                        self.a.cmhi_v(sz, U, b, U);
                    }
                    self.a.vorr(T, T, U);
                    self.a.vand(ACC, ACC, T);
                }
                self.a.vnot(ACC, ACC);
            }
            self.a.shrn4_8b(ACC, ACC);
            self.a.fmov_from_fp(true, T2, ACC);
            // only b's valid elements
            self.a.and(true, T2, T2, T1);
        }
        // IntRes2: the polarity (imm8[5:4]: 1 negates all n elements, 3 the valid ones)
        match imm >> 4 & 3 {
            1 => self.a.orn(true, T2, ZR, T2),
            3 => self.a.eor(true, T2, T2, T1),
            _ => {}
        }
        // ECX: the least (or, imm8[6], the most) significant set element, n when none
        if imm & 0x40 != 0 {
            self.a.clz(true, X16, T2);
            self.a.mov_imm(false, X17, 63);
            self.a.sub(false, X16, X17, X16);
            self.a.lsr_imm(false, X16, X16, shift);
            self.a.mov_imm(false, X17, n as u64);
            self.a.cmp_imm(true, T2, 0);
            self.a.csel(false, gp(1), X16, X17, Cond::Ne);
        } else {
            self.a.rbit(true, X16, T2);
            self.a.clz(true, X16, X16);
            self.a.lsr_imm(false, gp(1), X16, shift);
        }
        if live & fl::ARITH == 0 {
            return true;
        }
        // CF = IntRes2 != 0, ZF = b has a zero element, SF = a has one, OF = IntRes2[0];
        // AF = PF = 0 (the zero element exists exactly when the validity mask is not all ones)
        self.a.cmp_imm(true, T2, 0);
        self.a.cset(true, X16, Cond::Ne);
        self.a.cmn_imm1(T1);
        self.a.cset(true, X17, Cond::Ne);
        self.a.orr_lsl(true, X16, X16, X17, 6);
        self.a.cmn_imm1(T0);
        self.a.cset(true, X17, Cond::Ne);
        self.a.orr_lsl(true, X16, X16, X17, 7);
        self.a.and_imm(true, X17, T2, 1);
        self.a.orr_lsl(true, X16, X16, X17, 11);
        self.a.ldr_uoff(8, X17, ST, off::RFLAGS);
        self.a.mov_imm(true, T2, fl::ARITH);
        self.a.bic(true, X17, X17, T2);
        self.a.orr(true, X17, X17, X16);
        self.a.str_uoff(8, X17, ST, off::RFLAGS);
        self.a.movz(true, FOP, MATERIALIZED as u32, 0);
        self.fop_stale = false;
        self.known = Some((MATERIALIZED, 0));
        true
    }
}

/// Pure held2 rule shared by [`Tr::taken_edge_held`] (plain `Op::Jcc` and unit-fork `Taken::Exit`
/// arms): pass `kept` only when no exit record was pending and a record (`known` or `exit_known`)
/// is present to convert from.
fn taken_edge_held(
    kept: Option<u64>,
    had_exit_rec: bool,
    has_known: bool,
    has_exit_known: bool,
) -> Option<u64> {
    kept.filter(|_| !had_exit_rec && (has_known || has_exit_known))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A native binding's entry window is in the runs `Jit::publish` rehashes after the
    /// protection: a write into it (between `window_matches` and the protection) changes the
    /// hash, so the block is not published from the window that is gone (x86-emulator.md 10.19).
    /// (A whole-block test needs guest code below 4 GiB, which a test binary's page zero holds.)
    #[test]
    fn a_binding_window_write_changes_the_rehash() {
        let mut code = vec![0x90u8; 64];
        let base = code.as_mut_ptr() as u64;
        let nb = super::super::native::NativeBind {
            f: None,
            ctx: 0,
            intrinsic: super::super::native::Intrinsic::None,
            leaf: false,
            head: u128::from_le_bytes([0x90; 16]),
            keep: u128::MAX,
            aux: 0,
            thunk: 0,
            thunk_expect: 0,
            stable_id: 0,
        };
        let mut h = CodeHash::new();
        hash_window(&mut h, base + 8, &nb);
        h.inst(base + 13, &code[13..14]);
        assert_eq!(h.1, vec![(base + 8, 16), (base + 13, 1)]);
        assert_eq!(rehash(&h.1), Some(h.0));
        code[8] = 0xcc; // the hot-patch padding before the entry
        assert_ne!(rehash(&h.1), Some(h.0));
        code[8] = 0x90;
        code[23] = 0xcc; // the window's last byte
        assert_ne!(rehash(&h.1), Some(h.0));
        // a window that changed after `window_matches` (before it was hashed): the hash
        // never matches memory, so the block is translated again
        let mut h = CodeHash::new();
        hash_window(&mut h, base + 8, &nb);
        assert_ne!(rehash(&h.1), Some(h.0));
    }

    /// A block placed at two addresses differs only in its relocated branches, each of which
    /// reaches its absolute target from where it was placed.
    #[test]
    fn placement_changes_only_the_relocated_branches() {
        let mut a = Asm::new();
        let mut relocs = Vec::new();
        a.e(0xd503_201f); // nop
        reloc(&mut a, &mut relocs, false, 0x10_0000_2000);
        a.e(0xd503_201f);
        reloc(&mut a, &mut relocs, true, 0x10_0000_0040);
        let out = |code: Vec<u32>, relocs: Vec<(u32, bool, usize)>| {
            #[cfg(feature = "test-hooks")]
            let fin = (code.len() * 4) as u32;
            Out {
                code,
                #[cfg(feature = "test-hooks")]
                fin,
                ninsts: 0,
                nhelpers: 0,
                flags_calls: false,
                guest_lo: 0,
                guest_end: 0,
                bounds: Vec::new(),
                states: Vec::new(),
                other_records: false,
                deps: Vec::new(),
                body: None,
                hash: 0,
                hashed: Vec::new(),
                relocs,
                hrelocs: Vec::new(),
                slots: Vec::new(),
                grelocs: None,
                tags: Vec::new(),
                zone_entry: None,
                zone_x: Vec::new(),
                bcond_slots: Vec::new(),
                conts: Vec::new(),
                ics: Vec::new(),
                ic_skips: Vec::new(),
                loops: false,
                pure_ret_leaf: false,
                loop_head: None,
                checked: false,
                region: false,
                unit: false,
                inl_big: Vec::new(),
                ic_inl_used: false,
                dead_check_end: 0,
            }
        };
        let (mut x, mut y) = (
            out(a.code.clone(), relocs.clone()),
            out(a.code, relocs.clone()),
        );
        let (bx, by) = (0x10_0000_1000usize, 0x10_0080_0000usize);
        x.place(bx);
        y.place(by);
        for (k, (wx, wy)) in x.code.iter().zip(&y.code).enumerate() {
            match relocs.iter().find(|r| r.0 as usize == 4 * k) {
                None => assert_eq!(wx, wy, "word {k}"),
                Some(&(p, bl, to)) => {
                    assert_ne!(wx, wy, "word {k}");
                    let enc = if bl { a64::bl_word } else { a64::b_word };
                    assert_eq!(*wx, enc(bx + p as usize, to));
                    assert_eq!(*wy, enc(by + p as usize, to));
                }
            }
        }
    }

    /// The ARM64EC function an x64 system-call stub stands for (16-byte aligned, its entry
    /// thunk offset odd in the word before it).
    /// (32 bytes: `code_readable(ec - 4)` probes 15 bytes from there)
    #[repr(C, align(16))]
    struct FakeEc([u32; 8]);
    static FAKE_EC: FakeEc = FakeEc([0, 0x41, 0xd65f_03c0, 0, 0, 0, 0, 0]);

    unsafe extern "C" fn fake_resolver(_rip: u64) -> u64 {
        &FAKE_EC.0[2] as *const u32 as u64
    }

    fn words_with(cfg: Config, code: &[u8]) -> Vec<u32> {
        let mut jit = Jit::new(cfg);
        translate(&mut jit, code.as_ptr() as u64)
            .expect("translated")
            .code
    }

    /// The ordered fallbacks (no hardware TSO) exempt RSP-based accesses only: an RBP-based
    /// load and store stay LDAPUR/STLUR under RCpc (RBP can point at shared data).
    #[test]
    fn tso_rbp_stays_ordered() {
        let stlur = |c: &[u32]| {
            c.iter()
                .filter(|&&x| x & 0xffe0_0c00 == 0xd900_0000)
                .count()
        };
        let ldapur = |c: &[u32]| {
            c.iter()
                .filter(|&&x| x & 0xffe0_0c00 == 0xd940_0000)
                .count()
        };
        let rcpc = Config {
            tso: Tso::Rcpc,
            ..Config::default()
        };
        // mov %rax,8(%rbp); mov 8(%rbp),%rcx; ret
        let rbp = [0x48u8, 0x89, 0x45, 0x08, 0x48, 0x8b, 0x4d, 0x08, 0xc3, 0xcc];
        // mov %rax,8(%rsp); mov 8(%rsp),%rcx; ret
        let rsp = [
            0x48u8, 0x89, 0x44, 0x24, 0x08, 0x48, 0x8b, 0x4c, 0x24, 0x08, 0xc3, 0xcc,
        ];
        let c = words_with(rcpc, &rbp);
        assert_eq!((stlur(&c), ldapur(&c)), (1, 1), "RBP-based: ordered");
        let c = words_with(rcpc, &rsp);
        assert_eq!((stlur(&c), ldapur(&c)), (0, 0), "RSP-based: exempt");
    }

    /// Under TSO LFENCE emits no barrier and MFENCE one DMB ISH; SFENCE
    /// emits none under hardware TSO and DMB ISHST otherwise; without
    /// TSO LFENCE is DMB ISHLD. LFENCE; RDTSC keeps a DMB ISH before the ordered read;
    /// RDTSC; LFENCE is an ISB; a dropped barrier an RDTSC elsewhere needs goes through
    /// CpuState::fence_owed (row 253 N1).
    #[test]
    fn fences_follow_the_memory_model() {
        const ISH: u32 = 0xd503_3bbf;
        const ISHLD: u32 = 0xd503_39bf;
        const ISHST: u32 = 0xd503_3abf;
        const ISB: u32 = 0xd503_3fdf;
        let n = |c: &[u32], w: u32| c.iter().filter(|&&x| x == w).count();
        let cfg = |tso| Config {
            tso,
            ..Config::default()
        };
        // lfence; sfence; mfence; mov eax, 1; ret
        let f = [
            0x0fu8, 0xae, 0xe8, 0x0f, 0xae, 0xf8, 0x0f, 0xae, 0xf0, 0xb8, 1, 0, 0, 0, 0xc3, 0xcc,
            0xcc,
        ];
        // mov eax, 1; ret
        let base = [0xb8u8, 1, 0, 0, 0, 0xc3, 0xcc, 0xcc];
        for tso in [Tso::Hardware, Tso::Rcpc, Tso::None] {
            let (c, b) = (words_with(cfg(tso), &f), words_with(cfg(tso), &base));
            let extra = |w| n(&c, w) - n(&b, w);
            let none = tso == Tso::None;
            let soft = tso != Tso::Hardware;
            assert_eq!(
                (extra(ISH), extra(ISHLD), extra(ISHST)),
                (1, none as usize, soft as usize),
                "{tso:?}"
            );
        }
        // VMMATE_X86_FENCE_LITE=0: every fence a DMB ISH, as before
        let old = Config {
            fence_lite: false,
            ..cfg(Tso::Hardware)
        };
        let (c, b) = (words_with(old, &f), words_with(old, &base));
        assert_eq!(n(&c, ISH) - n(&b, ISH), 3, "fence_lite off");
        // lfence; rdtsc; ret and rdtsc; lfence; ret under hardware TSO
        let lr = [0x0fu8, 0xae, 0xe8, 0x0f, 0x31, 0xc3, 0xcc, 0xcc];
        let rl = [0x0fu8, 0x31, 0x0f, 0xae, 0xe8, 0xc3, 0xcc, 0xcc];
        let b = words_with(cfg(Tso::Hardware), &base);
        let c = words_with(cfg(Tso::Hardware), &lr);
        assert_eq!(n(&c, ISH) - n(&b, ISH), 1, "LFENCE; RDTSC");
        let c = words_with(cfg(Tso::Hardware), &rl);
        assert_eq!(
            n(&c, ISH) - n(&b, ISH),
            1,
            "RDTSC; LFENCE: the block's first RDTSC"
        );
        // without FEAT_ECV (M1) a block's first RDTSC has an ISB of its own
        let isb = 1 + usize::from(!super::super::has_ecv());
        assert_eq!(n(&c, ISB) - n(&b, ISB), isb, "RDTSC; LFENCE");
        // lfence; jmp +0; ret: no DSB, the dropped DMB recorded in CpuState::fence_owed (a
        // STRB of W16 = 1) for the next block's RDTSC; LFENCE; RDTSC records nothing (the RDTSC
        // emits the DMB); a block's first RDTSC tests the record (LDRB W16, CBZ)
        const DSB: u32 = 0xd503_3b9f;
        let owed = |op: u32| op | (crate::state::off::FENCE_OWED << 10) | (ST << 5) | X16;
        let lj = [0x0fu8, 0xae, 0xe8, 0xeb, 0x00, 0xc3, 0xcc, 0xcc];
        let plain = Config {
            rdtsc_plain: true,
            ..cfg(Tso::Hardware)
        };
        for c in [cfg(Tso::Hardware), plain] {
            let w = words_with(c, &lj);
            assert_eq!(n(&w, DSB), 0, "LFENCE; JMP");
            assert_eq!(n(&w, owed(0x3900_0000)), 1, "LFENCE; JMP owes");
        }
        let c = words_with(cfg(Tso::Hardware), &lr);
        assert_eq!(n(&c, owed(0x3900_0000)), 0, "LFENCE; RDTSC owes nothing");
        let c = words_with(cfg(Tso::Hardware), &rl);
        assert_eq!(
            n(&c, owed(0x3940_0000)),
            1,
            "a block's first RDTSC reads the record"
        );
    }

    /// With `prefetch`, PREFETCHT0 [rsi+8] is PRFUM PLDL1KEEP and
    /// PREFETCHW [rdi] PRFUM PSTL1KEEP; without it nothing.
    #[test]
    fn prefetch_is_a_prfum_only_when_asked() {
        // prefetcht0 8(%rsi); prefetchw (%rdi); mov eax, 1; ret
        let code = [
            0x0fu8, 0x18, 0x4e, 0x08, 0x0f, 0x0d, 0x0f, 0xb8, 1, 0, 0, 0, 0xc3, 0xcc, 0xcc,
        ];
        let prfum = |c: &[u32]| -> Vec<u32> {
            c.iter()
                .filter(|&&w| w & 0xffe0_0c00 == 0xf880_0000)
                .map(|w| w & 31)
                .collect()
        };
        let on = Config {
            prefetch: true,
            ..Config::default()
        };
        assert_eq!(prfum(&words_with(on, &code)), [0, 16]);
        assert!(prfum(&words_with(Config::default(), &code)).is_empty());
    }

    /// With `afp` (FPCR.NEP) ADDSS and SQRTSS write the destination
    /// directly, an FADD/FSQRT with Rd = Rn (Rd for SQRT) and no INS; without it, the
    /// temporary and an INS.
    #[test]
    fn afp_scalar_sse_writes_the_destination() {
        let ins = |c: &[u32]| {
            c.iter()
                .filter(|&&w| w & 0xffe0_8400 == 0x6e00_0400)
                .count()
        };
        let fadd_in_place = |c: &[u32]| {
            c.iter()
                .any(|&w| w & 0xff20_fc00 == 0x1e20_2800 && w & 31 == (w >> 5) & 31)
        };
        let afp = Config {
            afp: true,
            ..Config::default()
        };
        // addss xmm0, xmm1; ret
        let add = [0xf3u8, 0x0f, 0x58, 0xc1, 0xc3, 0xcc, 0xcc];
        let (on, off) = (words_with(afp, &add), words_with(Config::default(), &add));
        assert!(fadd_in_place(&on), "{on:08x?}");
        assert_eq!(ins(&off) - ins(&on), 1);
        // sqrtsd xmm2, xmm3; ret
        let sqrt = [0xf2u8, 0x0f, 0x51, 0xd3, 0xc3, 0xcc, 0xcc];
        let (on, off) = (words_with(afp, &sqrt), words_with(Config::default(), &sqrt));
        assert_eq!(ins(&off) - ins(&on), 1);
    }

    /// TSC-PAUSE: PAUSE is one ISB with `pause_isb`, nothing without it.
    #[test]
    fn pause_is_an_isb_only_when_asked() {
        // pause; mov eax, 1; ret
        let code = [0xf3u8, 0x90, 0xb8, 1, 0, 0, 0, 0xc3, 0xcc, 0xcc];
        let rip = code.as_ptr() as u64;
        let isb = |c: &[u32]| c.iter().filter(|&&w| w == 0xd503_3fdf).count();
        let count = |on: bool| {
            let mut jit = Jit::new(Config {
                pause_isb: on,
                ..Config::default()
            });
            let a = translate(&mut jit, rip).expect("translated");
            (isb(&a.code), a.code.len())
        };
        let (off, len_off) = count(false);
        let (on, len_on) = count(true);
        assert_eq!((on, len_on), (off + 1, len_off + 1));
    }

    /// `block_spin` adds only a register loop at entry (`sub x16, x16, #1`; `cbnz x16` back):
    /// no load, store or barrier more than without it, and nothing at all when it is 0.
    #[test]
    fn block_spin_is_a_register_only_loop() {
        let code = [0xb8u8, 1, 0, 0, 0, 0x01, 0xc8, 0xc3, 0xcc, 0xcc];
        let rip = code.as_ptr() as u64;
        let mem = |w: &u32| w & 0x0a00_0000 == 0x0800_0000;
        let barrier = |w: &u32| w & 0xffff_f01f == 0xd503_301f;
        let pair = |c: &[u32]| {
            c.windows(2)
                .filter(|p| p[0] == 0xd100_0610 && p[1] == 0xb5ff_fff0)
                .count()
        };
        let mut base = None;
        for spin in [0u32, 7, 100_000] {
            let mut jit = Jit::new(Config {
                block_spin: spin,
                ..Config::default()
            });
            let a = translate(&mut jit, rip).expect("translated");
            let counts = (
                a.code.iter().filter(|w| mem(w)).count(),
                a.code.iter().filter(|w| barrier(w)).count(),
            );
            assert_eq!(pair(&a.code), (spin != 0) as usize, "spin {spin}");
            match base {
                None => base = Some((counts, a.code.len())),
                Some((c, len)) => {
                    assert_eq!(counts, c, "spin {spin}: memory accesses or barriers added");
                    assert!(a.code.len() <= len + 2 + 4, "spin {spin}");
                }
            }
        }
    }

    /// Under the every-block check a system-call stub is translated as its x64 code (checked),
    /// unless `check_keeps_inline_stubs` leaves it the inline ARM64EC call.
    #[test]
    fn every_block_check_keeps_stubs_inline_only_when_asked() {
        let mut stub = [0u8; 64];
        stub[..24].copy_from_slice(&[
            0x4c, 0x8b, 0xd1, 0xb8, 0x23, 0, 0, 0, 0xf6, 0x04, 0x25, 0x08, 0x03, 0xfe, 0x7f, 0x01,
            0x75, 0x03, 0x0f, 0x05, 0xc3, 0xcd, 0x2e, 0xc3,
        ]);
        let rip = stub.as_ptr() as u64;
        for (keep, inline) in [(false, false), (true, true)] {
            let mut jit = Jit::new(Config {
                inline_ec: true,
                given_up_checks: true,
                check_every_block: true,
                check_keeps_inline_stubs: keep,
                ..Config::default()
            });
            jit.set_x64_resolver(fake_resolver);
            let a = translate(&mut jit, rip).expect("translated");
            assert_eq!(
                a.hrelocs == vec![(0, HostRel::SyscallEc(rip))],
                inline,
                "keep {keep}"
            );
            assert_eq!(a.checked, !inline, "keep {keep}");
        }
    }

    /// The store split (X86-ABI-AUDIT S1) is behind `Config::given_up_checks` alone. SIG2's
    /// entry-checked retry for an untracked writable page (`Jit::check_untracked`, on by
    /// default) keeps its block whole without the switch and ends it after the first store
    /// with it, as a block the switch itself makes checked does. The switch changes no word
    /// of a block that is not checked.
    #[test]
    fn checked_blocks_end_after_stores_only_with_the_given_up_switch() {
        // mov [rbx],eax; add eax,1; mov [rbx+8],eax; push rax; pop rcx; ret
        let mut code = [0u8; 64];
        code[..11].copy_from_slice(&[
            0x89, 0x03, 0x83, 0xc0, 0x01, 0x89, 0x43, 0x08, 0x50, 0x59, 0xc3,
        ]);
        let rip = code.as_ptr() as u64;
        let (whole, cut) = ((6, rip + 11), (1, rip + 2));
        let mut words = Vec::new();
        // (the switch, check_untracked, check_every_block: checked, the block's extent)
        for (switch, untracked, every, checked, want) in [
            (false, false, false, false, whole),
            (false, true, false, true, whole),
            (true, false, false, false, whole),
            (true, true, false, true, cut),
            (true, false, true, true, cut),
        ] {
            let mut jit = Jit::new(Config {
                given_up_checks: switch,
                check_every_block: every,
                ..Config::default()
            });
            jit.check_untracked = untracked;
            let a = translate(&mut jit, rip).expect("translated");
            let what = format!("switch {switch} untracked {untracked} every {every}");
            assert_eq!(a.checked, checked, "{what}");
            assert_eq!((a.ninsts, a.guest_end), want, "{what}");
            words.push(a.code);
        }
        assert_eq!(words[0], words[2], "an unchecked block with the switch on");
    }

    /// An x64 system-call stub's block holds its ARM64EC target only at a SyscallEc
    /// relocation: a salted second translation (the perturbation check) differs from the
    /// first exactly in the relocated words, and the sequence there loads the target.
    #[test]
    fn syscall_stub_target_is_relocated() {
        let mut stub = [0u8; 64];
        stub[..24].copy_from_slice(&[
            0x4c, 0x8b, 0xd1, 0xb8, 0x23, 0, 0, 0, 0xf6, 0x04, 0x25, 0x08, 0x03, 0xfe, 0x7f, 0x01,
            0x75, 0x03, 0x0f, 0x05, 0xc3, 0xcd, 0x2e, 0xc3,
        ]);
        let rip = stub.as_ptr() as u64;
        let cfg = Config {
            inline_ec: true,
            ..Config::default()
        };
        let mut jit = Jit::new(cfg);
        jit.set_x64_resolver(fake_resolver);
        // SAFETY: `fake_resolver` only returns the address of a static
        let ec = unsafe { fake_resolver(0) };
        let a = translate(&mut jit, rip).expect("translated");
        jit.perturb_salt = crate::jit::hostscan::SALT;
        let b = translate(&mut jit, rip).expect("translated");
        jit.perturb_salt = 0;
        assert_eq!(a.hrelocs, vec![(0, HostRel::SyscallEc(rip))]);
        assert_eq!(a.hrelocs, b.hrelocs);
        assert_eq!(a64::mov_imm_fixed_value(&a.code, 0), Some(ec));
        for (k, (x, y)) in a.code.iter().zip(&b.code).enumerate() {
            if k >= 4 {
                assert_eq!(x, y, "word {k} differs outside the relocation");
            }
        }
        assert_ne!(a.code[..4], b.code[..4]);
    }

    /// FWAIT can fault only under Config::fp_exceptions (#MF, [`fp_fault`]): under
    /// Config::fault_flags alone it reads no flag, as when it decoded as NOP.
    /// Before the fix it read every flag there.
    #[test]
    fn fwait_reads_the_flags_only_under_fp_exceptions() {
        let i = crate::decode::decode_mode(&[0x9b], 0x1000, false).unwrap();
        assert_eq!(i.op, Op::Fwait);
        let c = Config {
            fault_flags: true,
            fp_exceptions: crate::fpx::Switch::Off,
            ..Config::default()
        };
        assert_eq!(flag_rw_faults(&i, &c).0, 0);
        let c = Config {
            fp_exceptions: crate::fpx::Switch::Interp,
            ..c
        };
        assert_eq!(flag_rw_faults(&i, &c).0, fl::ARITH);
    }

    /// The taken-edge helper shared by the plain `Op::Jcc` arm and
    /// the unit-fork `Taken::Exit` arm drops the held host-NZCV producer kind whenever an exit
    /// record was pending (`had_exit_rec`) or no record (`known` / `exit_known`) is present.
    #[test]
    fn taken_edge_held_drops_held_nzcv_when_exit_rec_was_pending() {
        assert_eq!(taken_edge_held(Some(SUB), true, true, false), None);
        assert_eq!(taken_edge_held(Some(SUB), true, false, true), None);
        assert_eq!(taken_edge_held(Some(SUB), false, false, false), None);
        assert_eq!(taken_edge_held(Some(SUB), false, true, false), Some(SUB));
        assert_eq!(taken_edge_held(Some(SUB), false, false, true), Some(SUB));
        assert_eq!(taken_edge_held(None, false, true, true), None);
    }

    #[test]
    fn j4_j2a_clobber_guard_catches_clobbers_and_allows_materialize_bracket() {
        let preserved = [X16, T0, T1, RING];
        // Clean carrier/flags words must pass.
        let mut clean = Asm::new();
        clean.eor(true, FS1, FS1, FS2);
        clean.mrs_nzcv(FS2);
        clean.movz(true, FOP, NZCV_OP as u32, 0);
        assert!(check_preserved(&clean.code, &preserved, false));
        assert!(check_preserved(&clean.code, &preserved, true));

        // Direct writes to X16, T0, T1, RING must fail.
        for r in preserved {
            let mut bad = Asm::new();
            bad.mov(true, r, 0);
            assert!(
                !check_preserved(&bad.code, &preserved, true),
                "mov x{r} must trip check_preserved"
            );
        }

        // Unbracketed BL / BLR must fail even with allow_materialize=true.
        let mut unbracketed = Asm::new();
        unbracketed.bl_rel(16);
        assert!(!check_preserved(&unbracketed.code, &preserved, true));
        let mut unbracketed_blr = Asm::new();
        unbracketed_blr.blr(X17);
        assert!(!check_preserved(&unbracketed_blr.code, &preserved, true));

        // Recognised stp/ldp save/restore bracket around HostSlot::Materialize must pass when
        // allow_materialize=true, and fail when allow_materialize=false (J2a).
        let mut mat = Asm::new();
        mat.stp_pre(T0, T1, a64::SP, -32);
        mat.stp(X16, X17, a64::SP, 16);
        mat.ldr_uoff(8, T0, TBL, super::HostSlot::Materialize.off());
        mat.mov_imm(true, T1, 8);
        mat.bl_rel(64);
        mat.ldp(X16, X17, a64::SP, 16);
        mat.ldp_post(T0, T1, a64::SP, 32);
        assert!(check_preserved(&mat.code, &preserved, true));
        assert!(!check_preserved(&mat.code, &preserved, false));

        // A bracket around a non-Materialize helper slot must fail.
        let mut other_helper = Asm::new();
        other_helper.stp_pre(T0, T1, a64::SP, -32);
        other_helper.stp(X16, X17, a64::SP, 16);
        other_helper.ldr_uoff(8, T0, TBL, super::HostSlot::SaveCf.off());
        other_helper.mov_imm(true, T1, 8);
        other_helper.bl_rel(64);
        other_helper.ldp(X16, X17, a64::SP, 16);
        other_helper.ldp_post(T0, T1, a64::SP, 32);
        assert!(!check_preserved(&other_helper.code, &preserved, true));

        // Writing RING (not saved by the bracket) inside a Materialize bracket must fail.
        let mut clobber_ring = Asm::new();
        clobber_ring.stp_pre(T0, T1, a64::SP, -32);
        clobber_ring.stp(X16, X17, a64::SP, 16);
        clobber_ring.mov(true, RING, 0);
        clobber_ring.ldr_uoff(8, T0, TBL, super::HostSlot::Materialize.off());
        clobber_ring.mov_imm(true, T1, 8);
        clobber_ring.bl_rel(64);
        clobber_ring.ldp(X16, X17, a64::SP, 16);
        clobber_ring.ldp_post(T0, T1, a64::SP, 32);
        assert!(!check_preserved(&clobber_ring.code, &preserved, true));

        // NIT 2: writing any other guarded register not saved by the Materialize bracket
        // (outside {T0, T1, X16, X17}) must also fail.
        let preserved_extra = [X16, T0, T1, RING, RSP_];
        let mut clobber_rsp = Asm::new();
        clobber_rsp.stp_pre(T0, T1, a64::SP, -32);
        clobber_rsp.stp(X16, X17, a64::SP, 16);
        clobber_rsp.mov(true, RSP_, 0);
        clobber_rsp.ldr_uoff(8, T0, TBL, super::HostSlot::Materialize.off());
        clobber_rsp.mov_imm(true, T1, 8);
        clobber_rsp.bl_rel(64);
        clobber_rsp.ldp(X16, X17, a64::SP, 16);
        clobber_rsp.ldp_post(T0, T1, a64::SP, 32);
        assert!(!check_preserved(&clobber_rsp.code, &preserved_extra, true));
    }

    /// OPT-X64 Item 2 review findings 1 & 5:
    fn new_tr<'a>(jit: &'a mut Jit, cfg: Config, stubs: Stubs) -> Tr<'a> {
        Tr {
            jit,
            a: Asm::new(),
            relocs: Vec::new(),
            hrelocs: Vec::new(),
            grelocs: Vec::new(),
            nopic: false,
            riprel: false,
            start: 0x1000,
            cfg,
            stubs,
            known: None,
            nzcv: None,
            nz_cur: None,
            elide: false,
            fuse_jcc_cc: None,
            fused_br: None,
            imul_next_of: false,
            imul_next_dst: 0,
            f2: None,
            f2_faults: Vec::new(),
            f2_nz: None,
            fop_stale: false,
            jcc_end_fall: None,
            jcc_end_taken: None,
            exit_rec: None,
            slots: Vec::new(),
            out_slots: Vec::new(),
            out_conts: Vec::new(),
            faults: Vec::new(),
            nan_slow: Vec::new(),
            x87_tail: Vec::new(),
            x87z: false,
            x87_spans: Vec::new(),
            div_tail: Vec::new(),
            x87_done: usize::MAX,
            x87_carried: Vec::new(),
            x87_top_stale: false,
            x87_c1_dead: false,
            x87_vc: 0,
            x87_off: 0,
            x87_vc_on: false,
            nan_slow2: Vec::new(),
            ind_miss: Vec::new(),
            inl: Inl::Plain,
            inl_miss: Vec::new(),
            ic_inl_miss: Vec::new(),
            safe_point: None,
            t2f_ask: None,
            nhelpers: 0,
            bounds: Vec::new(),
            deps: Vec::new(),
            x64_heap_hashed: Vec::new(),
            site_done: None,
            direct: Vec::new(),
            last_addr: 0x1000,
            crt_t1: false,
            mem_hint: None,
            ad_next: None,
            ad_carry: None,
            ad_src: false,
            mmx_run: false,
            prev_fence: false,
            fence_adj: false,
            prev_rdtsc: false,
            mmx_se: 0,
            hi_zero: 0,
            yc: avx::YCache::new(cfg.vra),
            mbk: None,
            next_maddubs: None,
            #[cfg(debug_assertions)]
            vra_guard_start: None,
            xeq: [XEQ_NONE; 16],
            gpr_alias: [(GALIAS_NONE, 0); 16],
            xjoin: Vec::new(),
            ydefer: false,
            mm_defer: false,
            mmx_warm_ok: true,
            warm_head: None,
            mm_head: None,
            mm_ok: false,
            warm_mm: None,
            mm_back: None,
            ymain: true,
            yc_head: None,
            yc_back: None,
            yc_read: 0,
            yc_written: 0,
            ymarks: Vec::new(),
            ywb_failed: false,
            mmxr_failed: false,
            mmxr_start: false,
            pool_reloads: Vec::new(),
            mmxr_body: None,
            ystart: false,
            ystart_rec: (0, [0; 16]),
            pool_exhausted: None,
            pool_helper: Vec::new(),
            zone_in: None,
            zone_x: Vec::new(),
            bcond_slots: Vec::new(),
            zone_self: Vec::new(),
            carrier: true,
            carried: false,
            cform: None,
            cform_broken: false,
            cform_entry: None,
            slots_c: Vec::new(),
            nz_back: None,
            entry_flags_live: true,
            entry_live: true,
            flags_dead_in: false,
            head_lazy_back: true,
            nzcv_live_from: None,
            #[cfg(debug_assertions)]
            nzcv_trim_windows: Vec::new(),
            exit_known: None,
            edge_held: None,
            lane_a: None,
            conts: Vec::new(),
            ics: Vec::new(),
            out_ics: Vec::new(),
            out_ic_skips: Vec::new(),
            lits32: Vec::new(),
            loops: false,
            loop_head: None,
            steady: false,
            steady_in: None,
            steady_head: None,
            steady_failed: false,
            steady_mm: None,
            steady_back: None,
            fallsb_fork: false,
            stale: Vec::new(),
            runs: Vec::new(),
            next_run: 0,
            defer: None,
            deferred: Vec::new(),
            defer_failed: false,
            x87_runs: Vec::new(),
            x87_next_run: 0,
            x87_scr: None,
            x87_scr_done: Vec::new(),
            x87_scr_slow: Vec::new(),
            x87_scr_failed: false,
            x87_f64_runs: Vec::new(),
            x87_f64_next: 0,
            x87_f64_join: None,
            x87_f64_done: Vec::new(),
            x87_static_failed: false,
            x87_g1_failed: false,
            x87_xit: None,
            x87_xits: Vec::new(),
            x87_ez: false,
            x87_neon_failed: false,
            rg: None,
            rg_bc: None,
            sm: false,
            sm_eager: Vec::new(),
            states: Vec::new(),
            other_records: false,
            fin: 0,
            insn_bound: 0,
            un: None,
        }
    }

    /// - `yc_head` / `warm_head` (under `head_lazy_back`) must clear `known`, `nzcv`, `nz_cur`,
    ///   and `nzcv_live_from` so no prefix consumer/exit emits from static `NZCV_OP` state.
    /// - Dead zero idioms (`xor eax, eax`) and dead compares (`cmp eax, eax`) must clear
    ///   `known` and `nzcv_live_from` under `carrier_edge_trim`.
    /// - `Popf` (after `nzcv_record`) must clear `nzcv_live_from`.
    /// - `nzcv_intact()` must reject a forward branch crossing `w0` and a `zone_in` landing
    ///   past `carrier_save()`.
    #[test]
    fn carrier_edge_trim_head_and_nzcv_live_from_invariants() {
        if !super::super::has_flagm() {
            return;
        }
        let cfg = Config::default()
            .with_levers(
                "every,ic,fault_flags,flags_nzcv,mmx_lazy,mmxv,mmxwb,mmxwarm,mmxr,zeroidiom,nzcv_carrier,carrier_edge_trim",
            )
            .unwrap();
        let mut jit = Jit::new(cfg);
        let stubs = jit.stubs;

        // 1. warm_head placement must clear known/nzcv/nz_cur/nzcv_live_from under head_lazy_back.
        {
            let mut t = new_tr(&mut jit, cfg, stubs);
            t.carrier_save();
            t.nz_cur = t.nzcv.take();
            let paddw = crate::decode::decode_mode(&[0x0f, 0xfd, 0xc1], 0x1000, false).unwrap();
            t.one(0x1000, &paddw, fl::ARITH, false);
            assert!(t.warm_head.is_some(), "warm_head must be placed");
            assert!(
                t.known.is_none()
                    && t.nzcv.is_none()
                    && t.nz_cur.is_none()
                    && t.nzcv_live_from.is_none(),
                "warm_head left stale static flag state: known={:?} nzcv={:?} nz_cur={:?} live_from={:?}",
                t.known,
                t.nzcv,
                t.nz_cur,
                t.nzcv_live_from
            );
        }

        // 2. Dead zero idiom (`xor eax, eax`) and dead `cmp eax, eax` must clear known and
        //    nzcv_live_from under carrier_edge_trim.
        {
            let mut t = new_tr(&mut jit, cfg, stubs);
            t.carrier_save();
            let xor_z = crate::decode::decode_mode(&[0x31, 0xc0], 0x1000, false).unwrap();
            t.one(0x1000, &xor_z, 0, false);
            assert!(
                t.known.is_none() && t.nzcv_live_from.is_none(),
                "dead xor eax,eax left stale state: known={:?} live_from={:?}",
                t.known,
                t.nzcv_live_from
            );
        }
        {
            let mut t = new_tr(&mut jit, cfg, stubs);
            t.carrier_save();
            let cmp_z = crate::decode::decode_mode(&[0x39, 0xc0], 0x1000, false).unwrap();
            t.one(0x1000, &cmp_z, 0, false);
            assert!(
                t.known.is_none() && t.nzcv_live_from.is_none(),
                "dead cmp eax,eax left stale state: known={:?} live_from={:?}",
                t.known,
                t.nzcv_live_from
            );
        }

        // 3. `Popf` (flags_nzcv path) must clear nzcv_live_from after its join.
        {
            let mut t = new_tr(&mut jit, cfg, stubs);
            t.carrier_save();
            let popf = crate::decode::decode_mode(&[0x9d], 0x1000, false).unwrap();
            t.one(0x1000, &popf, fl::ARITH, false);
            assert!(
                t.nzcv_live_from.is_none(),
                "Popf left stale nzcv_live_from={:?}",
                t.nzcv_live_from
            );
        }

        // 4. `nzcv_intact()` must reject a forward branch from before w0 landing at/after w0,
        //    and a `zone_in` landing past `carrier_save()`.
        {
            let mut t = new_tr(&mut jit, cfg, stubs);
            let br = t.a.bcond_fwd(Cond::Eq);
            t.carrier_save();
            let here = t.a.pos();
            t.a.fix_bcond(br, here);
            assert!(
                !t.nzcv_intact(),
                "nzcv_intact() accepted a forward branch crossing w0 into [w0, here)"
            );
        }
        {
            let mut t = new_tr(&mut jit, cfg, stubs);
            t.carrier_save();
            t.zone_in = Some(t.a.pos());
            assert!(
                !t.nzcv_intact(),
                "nzcv_intact() accepted a zone_in express entry landing past carrier_save()"
            );
        }

        // 5. Row 989 L1: `nzcv_intact()` must also reject the newly covered tail/head kinds:
        //    `loop_head`, `mmxr_body`, `x87_scr_slow`, `x87_xits`, and `zone_self`.
        {
            let mut t = new_tr(&mut jit, cfg, stubs);
            t.carrier_save();
            t.loop_head = Some(t.a.pos());
            assert!(!t.nzcv_intact(), "nzcv_intact() accepted loop_head >= b0");
        }
        {
            let mut t = new_tr(&mut jit, cfg, stubs);
            t.carrier_save();
            t.mmxr_body = Some((t.a.pos(), 0));
            assert!(!t.nzcv_intact(), "nzcv_intact() accepted mmxr_body >= b0");
        }
        {
            let mut t = new_tr(&mut jit, cfg, stubs);
            t.carrier_save();
            t.x87_scr_slow.push((t.a.pos(), 0));
            assert!(
                !t.nzcv_intact(),
                "nzcv_intact() accepted x87_scr_slow >= b0"
            );
        }
        {
            let mut t = new_tr(&mut jit, cfg, stubs);
            t.carrier_save();
            t.x87_xits.push((t.a.pos(), 0));
            assert!(!t.nzcv_intact(), "nzcv_intact() accepted x87_xits >= b0");
        }
        {
            let mut t = new_tr(&mut jit, cfg, stubs);
            t.carrier_save();
            t.zone_self.push(t.a.pos());
            assert!(!t.nzcv_intact(), "nzcv_intact() accepted zone_self >= b0");
        }

        // 6. Row 989 L1: link-stub metadata `ADR X17, slot` pointing to `end` of an empty
        //    trimmed window (`start == end`, e.g., bare `jmp target`) is allowed in `finish()`.
        {
            let mut t = new_tr(&mut jit, cfg, stubs);
            t.carrier_save();
            t.slot(0x2000);
            #[cfg(debug_assertions)]
            assert_eq!(
                t.nzcv_trim_windows.len(),
                1,
                "bare slot after carrier_save must record one empty trimmed window"
            );
            t.finish();
        }
    }

    #[cfg(debug_assertions)]
    fn assert_trim_window_panic(f: impl FnOnce()) {
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
        let err = res.expect_err("expected CARRIER_EDGE_TRIM debug_assert panic");
        let msg = err
            .downcast_ref::<&str>()
            .copied()
            .or_else(|| err.downcast_ref::<String>().map(|s| s.as_str()))
            .unwrap_or("<non-string panic payload>");
        assert!(
            msg.contains("CARRIER_EDGE_TRIM"),
            "expected panic message containing CARRIER_EDGE_TRIM, got: {msg}"
        );
    }

    /// Row 989 L1: `finish()`'s post-fix structural `debug_assert` must catch a branch targeting
    /// the `end` boundary of a trimmed window (skipping straight to the consumer/edge whose
    /// `msr nzcv, x7` was omitted).
    #[test]
    #[cfg(debug_assertions)]
    fn carrier_edge_trim_finish_assert_catches_branch_at_window_end() {
        if !super::super::has_flagm() {
            return;
        }
        assert_trim_window_panic(|| {
            let cfg = Config {
                nzcv_carrier: true,
                carrier_edge_trim: true,
                ..Config::default()
            };
            let mut jit = Jit::new(cfg);
            let stubs = jit.stubs;
            let mut t = new_tr(&mut jit, cfg, stubs);
            let br = t.a.bcond_fwd(Cond::Eq);
            t.carrier_save();
            t.a.add_imm(true, gp(0), gp(0), 1);
            t.carrier_out(None);
            assert_eq!(
                t.nzcv_trim_windows.len(),
                1,
                "carrier_out must record one trimmed window"
            );
            let at_end = t.a.pos();
            t.a.add_imm(true, gp(0), gp(0), 1);
            t.a.fix_bcond(br, at_end);
            t.finish();
        });
    }

    /// Row 989 L1: `finish()`'s post-fix structural `debug_assert` must catch any branch
    /// (`B`/`B.cond`/`CBZ`/`CBNZ`/`TBZ`/`TBNZ`) patched after `nzcv_intact()` that targets a
    /// trimmed NZCV window `[start, end]`.
    #[test]
    #[cfg(debug_assertions)]
    fn carrier_edge_trim_finish_assert_catches_branch_into_trimmed_window() {
        if !super::super::has_flagm() {
            return;
        }
        assert_trim_window_panic(|| {
            let cfg = Config {
                nzcv_carrier: true,
                carrier_edge_trim: true,
                ..Config::default()
            };
            let mut jit = Jit::new(cfg);
            let stubs = jit.stubs;
            // Build a synthetic block where a forward branch emitted before `carrier_save()` is
            // unpatched during `carrier_out()` (decoding as self, so `nzcv_intact()` misses it) and
            // is patched afterward to land strictly inside the trimmed window `[w0, end)`.
            let mut t = new_tr(&mut jit, cfg, stubs);
            let br = t.a.bcond_fwd(Cond::Eq);
            t.carrier_save();
            t.a.add_imm(true, gp(0), gp(0), 1);
            let inside = t.a.pos();
            t.a.add_imm(true, gp(0), gp(0), 1);
            t.carrier_out(None);
            assert_eq!(
                t.nzcv_trim_windows.len(),
                1,
                "carrier_out must record one trimmed window"
            );
            t.a.fix_bcond(br, inside);
            t.finish();
        });
    }

    /// Row 989 L1: `finish()`'s post-fix structural `debug_assert` must catch a non-link-slot
    /// `ADR` targeting a trimmed NZCV window `[start, end]`.
    #[test]
    #[cfg(debug_assertions)]
    fn carrier_edge_trim_finish_assert_catches_adr_into_trimmed_window() {
        if !super::super::has_flagm() {
            return;
        }
        assert_trim_window_panic(|| {
            let cfg = Config {
                nzcv_carrier: true,
                carrier_edge_trim: true,
                ..Config::default()
            };
            let mut jit = Jit::new(cfg);
            let stubs = jit.stubs;
            let mut t = new_tr(&mut jit, cfg, stubs);
            t.carrier_save();
            t.a.add_imm(true, gp(0), gp(0), 1);
            let inside = t.a.pos();
            t.a.add_imm(true, gp(0), gp(0), 1);
            t.carrier_out(None);
            assert_eq!(
                t.nzcv_trim_windows.len(),
                1,
                "carrier_out must record one trimmed window"
            );
            // Continuation-style ADR targeting strictly inside the trimmed window.
            let here = t.a.pos();
            t.a.adr(T1, inside as i64 - here as i64);
            t.finish();
        });
    }

    /// Guarded direct native call with `live_after == 0`, `fault_flags == false`, and
    /// `nzcv_carrier == true` must keep incoming arithmetic flags (`flags_dead_in == false`) so
    /// `native_entry_body` does not emit `MOVZ FOP, #MATERIALIZED` before a T0 decline into a
    /// guest body that reads EFLAGS; unguarded `call rel32` with `reads_in == 0` must retain
    /// the dead-entry reset.
    #[test]
    fn guarded_direct_call_keeps_incoming_flags_when_live_after_zero() {
        if !super::super::has_flagm() {
            return;
        }
        let cfg = Config {
            bits32: true,
            direct_native: true,
            direct_continue: true,
            nzcv_carrier: true,
            fault_flags: false,
            ..Config::default()
        };
        let reset_fop = {
            let mut a = Asm::new();
            a.movz(true, FOP, MATERIALIZED as u32, 0);
            a.code[0]
        };
        let nb = super::super::native::NativeBind {
            f: None,
            ctx: 0,
            intrinsic: super::super::native::Intrinsic::Memchr0,
            leaf: false,
            head: 0,
            keep: 0,
            aux: 0,
            thunk: 0,
            thunk_expect: 0,
            stable_id: 0,
        };
        let mut jit = Jit::new(cfg);
        let stubs = jit.stubs;

        // 1. Guarded indirect direct call (`call *(%ebx)`) with two native arms and `live == 0`:
        //    `direct_call_reads_in` must preserve `fl::ARITH` and neither arm may reset FOP.
        let call_ind = crate::decode::decode_mode(&[0xff, 0x13], 0x1000, true).unwrap();
        let mut d_guard = DirectSite {
            target: 0x2000,
            nb,
            iat: Some(0),
            alt: Some((0x3000, nb)),
            reads_in: 0,
        };
        d_guard.reads_in = direct_call_reads_in(&mut jit, &cfg, &d_guard);
        assert_eq!(d_guard.reads_in, fl::ARITH);
        {
            let mut t = new_tr(&mut jit, cfg, stubs);
            t.last_addr = 0x1004;
            t.direct.push((0x1000, d_guard));
            assert_eq!(t.inst_flag_rw(0x1000, &call_ind), (fl::ARITH, fl::ARITH));
            t.one(0x1000, &call_ind, 0, false);
            assert!(
                !t.a.code.contains(&reset_fop),
                "guarded direct call must not reset FOP=MATERIALIZED when live_after==0"
            );
        }

        // 2. Unguarded `call rel32` whose target kills flags (`reads_in == 0`): dead-entry
        //    reset must still fire even when post-call code reads callee flags (`live == fl::ARITH`).
        let call_rel =
            crate::decode::decode_mode(&[0xe8, 0xfb, 0x0f, 0x00, 0x00], 0x1000, true).unwrap();
        let d_dead = DirectSite {
            target: 0x2000,
            nb,
            iat: None,
            alt: None,
            reads_in: 0,
        };
        assert_eq!(
            direct_call_reads_in(
                &mut jit,
                &Config {
                    fault_flags: true,
                    ..cfg
                },
                &d_dead
            ),
            fl::ARITH
        );
        {
            let mut t = new_tr(&mut jit, cfg, stubs);
            t.last_addr = 0x1005;
            t.direct.push((0x1000, d_dead));
            assert_eq!(t.inst_flag_rw(0x1000, &call_rel), (0, fl::ARITH));
            t.one(0x1000, &call_rel, fl::ARITH, false);
            assert!(
                t.a.code.contains(&reset_fop),
                "unguarded direct call with dead incoming flags must keep FOP reset"
            );
        }

        // 3. Unguarded `call rel32` whose callee reads flags (`reads_in == fl::ARITH`): must keep
        //    incoming flags even when `live_after == 0`.
        let d_live = DirectSite {
            reads_in: fl::ARITH,
            ..d_dead
        };
        {
            let mut t = new_tr(&mut jit, cfg, stubs);
            t.last_addr = 0x1005;
            t.direct.push((0x1000, d_live));
            assert_eq!(t.inst_flag_rw(0x1000, &call_rel), (fl::ARITH, fl::ARITH));
            t.one(0x1000, &call_rel, 0, false);
            assert!(
                !t.a.code.contains(&reset_fop),
                "unguarded direct call reading incoming flags must not reset FOP"
            );
        }
    }
}

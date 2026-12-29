//! Pre-translating the blocks around an exchange (`Config::prelock`, `VMMATE_X86_PRELOCK`,
//! docs/designs/x86-emulator.md 10.65).
//!
//! Old mingw-w64 code guards one-time lock initialisation with a plain read followed by an
//! atomic exchange (`if (state == 0) { last = xchg(&state, 1); ... }`). On a real CPU the gap
//! between the read and the exchange is a few nanoseconds; in a block-at-a-time JIT the first
//! thread to take the slow branch stalls for a translation (tens of microseconds, or a
//! millisecond under lock contention), letting another thread complete initialisation in the
//! gap so the exchange overwrites `2` with `1` and a third thread's unlock skips the release.
//!
//! Only `XCHG` with memory counts: it writes whatever another thread did since the read. A
//! `LOCK CMPXCHG` compares again and the other `LOCK` forms keep the value there, so a long gap
//! before them changes nothing (and reference counts, most atomics in real code, cost nothing).
//!
//! Before translating a miss `X` near an exchange, we run a cheap read-only decode walk to find
//! the nearby untranslated blocks around the exchange, translate each neighbour first under its
//! own hold of the translation lock (`Step::Again`), then translate `X` last and pre-link the
//! group. `X` is not visible in the translation cache until its neighbours are.
//!
//! Known limits, where the gap stays as it was: a read behind a call inside `X` or more than
//! [`MAX_ROOT_INSTS`] instructions into it, and code on a page no thread has run yet.

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use vmmate_x86_funcdisc::decode::{self as fd, Flow, Mode, Op, Rm};

use super::{Jit, cache, code_avail, exec, smc, tier2, xcopy};

/// Straight-line walk budget from the miss entry `X`.
const MAX_ROOT_INSTS: usize = 16;
/// Straight-line walk budget per branch target after the exchange.
const MAX_TARGET_INSTS: usize = 16;
/// Instructions looked at past a branch for an exchange.
const MAX_PEEK_INSTS: usize = 4;
/// Conditional branches looked past between `X`'s start and the exchange (mingw-w64's lock has
/// two: is it 2, is it 0).
const MAX_PATH: usize = 3;
/// Entries of the walks-that-found-nothing memo ([`Memo`]).
const MEMO: usize = 4096;
/// Initial branch-following depth once an exchange has been passed.
const MAX_DEPTH: u8 = 2;
/// Maximum neighbour entries gathered for one miss.
pub(crate) const MAX_WANTED: usize = 8;
/// Bound on `Jit::prelock_slots` before clearing it.
pub(crate) const SLOTS_CAP: usize = 512;

/// Counters (`VMMATE_X86_STATS`, the LOCKPROF line), indexes into [`C`].
pub const GROUPS: usize = 0;
/// Neighbour blocks translated ahead of `X`.
pub const TRANSLATED: usize = 1;
/// Neighbour blocks loaded from the persistent cache ahead of `X`.
pub const CACHE_LOADED: usize = 2;
/// Direct links patched between `X` and its group.
pub const LINKS: usize = 3;
/// Wanted entries skipped (already translated, ineligible, or failed to compile).
pub const SKIPPED: usize = 4;
/// Groups cut short because the code cache was near its replacement floor.
pub const CUT_SHORT: usize = 5;
const N: usize = 6;
const NAMES: [&str; N] = [
    "groups",
    "translated",
    "cache-loaded",
    "links",
    "skipped",
    "cut-short",
];
pub(crate) static C: [AtomicU64; N] = [const { AtomicU64::new(0) }; N];

pub(crate) fn add(k: usize, n: u64) {
    C[k].fetch_add(n, Relaxed);
}

/// One line for `VMMATE_X86_STATS` and LOCKPROF (empty when no prelock group ran).
pub fn summary() -> String {
    let v: [u64; N] = std::array::from_fn(|k| C[k].load(Relaxed));
    if v[GROUPS] == 0 {
        return String::new();
    }
    let mut s = String::from("vmmate-x86: prelock:");
    for k in 0..N {
        s += &format!(" {} {}", NAMES[k], v[k]);
    }
    s
}

/// The counters (tests), in [`NAMES`]' order.
pub fn test_counts() -> [u64; N] {
    std::array::from_fn(|k| C[k].load(Relaxed))
}

/// Zero the counters (tests).
pub fn test_reset() {
    for c in &C {
        c.store(0, Relaxed);
    }
}

/// Per-thread prelock group in flight for one dispatcher miss ([`super::JitThread`]).
#[derive(Default)]
pub(crate) struct Group {
    /// Guest entry `X` of the miss.
    pub rip: u64,
    /// Neighbour entries to translate before `X` (at most [`MAX_WANTED`]).
    pub list: Vec<u64>,
    /// Index of the next entry in `list` to handle.
    pub next: usize,
    /// True once `list` has been computed for `rip`, bounding one miss to one walk.
    pub done: bool,
    /// `Jit::epoch` when the group began; pre-linking is skipped if the epoch moves.
    pub epoch: u64,
}

impl Group {
    pub(crate) fn clear(&mut self) {
        self.rip = 0;
        self.list.clear();
        self.next = 0;
        self.done = false;
        self.epoch = 0;
    }
}

/// Misses whose walk found nothing, by address and epoch (direct-mapped): a link target is
/// asked about again at its dispatch and at each cached block that leads to it.
pub(crate) struct Memo(Box<[(u64, u64)]>);

impl Memo {
    pub(crate) fn new() -> Memo {
        Memo(vec![(0, u64::MAX); MEMO].into_boxed_slice())
    }

    fn slot(rip: u64) -> usize {
        (rip ^ (rip >> 12)) as usize % MEMO
    }
}

/// What the walk needs to know of one instruction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    /// Goes on at the address.
    Seq(u64),
    /// Exchanges a register with memory (atomic with or without a `LOCK` prefix), then goes on.
    Exchange(u64),
    /// Goes to the address (threaded into the same JIT block).
    Jmp(u64),
    /// Goes to the first address or on at the second: both start JIT blocks.
    Cond(u64, u64),
    /// Ends the path (calls too).
    End,
}

/// Classify the instruction at `addr`. By `vmmate-x86-funcdisc`'s length and flow decoder, a
/// fraction of the translator's cost per instruction: the walk runs at every miss, and at every
/// block a warm start loads.
fn classify(bytes: &[u8], addr: u64, bits32: bool) -> Option<Kind> {
    let mode = if bits32 { Mode::X86 } else { Mode::X64 };
    let i = fd::decode(mode, bytes, addr).ok()?;
    let next = addr.wrapping_add(u64::from(i.len));
    let next = if bits32 { u64::from(next as u32) } else { next };
    Some(match i.flow {
        Flow::Seq if matches!(i.rm, Rm::Mem(_)) && i.op == Op::Other => {
            let opcode = bytes.iter().copied().find(|&b| {
                !matches!(
                    b,
                    0x26 | 0x2e | 0x36 | 0x3e | 0x64..=0x67 | 0xf0 | 0xf2 | 0xf3
                ) && (bits32 || b & 0xf0 != 0x40)
            });
            match opcode {
                Some(0x86 | 0x87) => Kind::Exchange(next),
                _ => Kind::Seq(next),
            }
        }
        Flow::Seq => Kind::Seq(next),
        Flow::Jmp => Kind::Jmp(i.target?),
        Flow::Jcc => Kind::Cond(i.target?, next),
        _ => Kind::End,
    })
}

/// Whether an instruction window at `addr` stays inside the guest's address space.
fn in_reach(addr: u64, bits32: bool) -> bool {
    let top: u64 = if bits32 { 1 << 32 } else { 1 << 47 };
    addr < top - 0x1000
}

/// Fault-safe read and classification of one guest instruction at `addr`.
///
/// This walk is only a hint, so it needs no SMC write-protection: each wanted block's real
/// translation reads and write-protects its own guest pages before publishing.
fn kind_at(win: &mut xcopy::Window, addr: u64, bits32: bool) -> Option<Kind> {
    // (one verified, readable page's bytes, copied for an instruction before this one)
    if let Some(b) = win.held(addr) {
        return classify(b, addr, bits32);
    }
    if !in_reach(addr, bits32) || !exec::verified(addr) {
        return None;
    }
    let last = addr + crate::decode::MAX_LEN as u64 - 1;
    let n = if (last >> 12) != (addr >> 12) && !exec::verified(last) {
        // Clamp to the verified 4 KiB page so an unverified neighbour page is never touched (the
        // copy below reports a fault itself); an instruction that spans into it does not decode.
        (0x1000 - (addr & 0xfff)) as usize
    } else {
        code_avail(addr)
    };
    if n == 0 {
        return None;
    }
    classify(win.bytes(addr, n)?, addr, bits32)
}

/// Whether the straight run at `start` (at most [`MAX_PEEK_INSTS`] instructions, following
/// direct unconditional JMPs, up to its first block end or conditional branch) holds an
/// exchange with memory.
fn straight_has_exchange(jit: &Jit, mut addr: u64, bits32: bool, win: &mut xcopy::Window) -> bool {
    for _ in 0..MAX_PEEK_INSTS {
        match kind_at(win, addr, bits32) {
            Some(Kind::Exchange(_)) => {
                return !jit.is_exit(addr) && jit.native_at(addr).is_none();
            }
            Some(Kind::Seq(next) | Kind::Jmp(next)) => addr = next,
            _ => return false,
        }
    }
    false
}

struct WalkCtx {
    rip: u64,
    bits32: bool,
    wanted: Vec<u64>,
    walked: Vec<u64>,
    win: xcopy::Window,
    /// The window of looks past a branch, so that they leave the walk's own.
    peek: xcopy::Window,
}

fn try_want(jit: &mut Jit, ctx: &mut WalkCtx, addr: u64) -> bool {
    if ctx.wanted.len() >= MAX_WANTED
        || ctx.wanted.contains(&addr)
        || !jit.prelock_eligible(ctx.rip, addr)
    {
        return false;
    }
    ctx.wanted.push(addr);
    true
}

fn walk(
    jit: &mut Jit,
    ctx: &mut WalkCtx,
    start: u64,
    mut after_exchange: bool,
    depth: u8,
    max_insts: usize,
) {
    if ctx.wanted.len() >= MAX_WANTED {
        return;
    }
    let mut addr = start;
    // The blocks between `start` and the exchange: every conditional branch's fall-through is a
    // JIT block of its own, and each one lies between the read in the first and the exchange
    // (`cmp eax, 2; je locked; test eax, eax; je take`), so all of them are translated ahead.
    let mut path = [0u64; MAX_PATH];
    let mut between = 0;
    for _ in 0..max_insts {
        if ctx.wanted.len() >= MAX_WANTED {
            return;
        }
        match kind_at(&mut ctx.win, addr, ctx.bits32) {
            // (a direct unconditional JMP is threaded into the block: the same path)
            Some(Kind::Seq(next) | Kind::Jmp(next)) => addr = next,
            Some(Kind::Exchange(next)) => {
                after_exchange = true;
                for &a in &path[..std::mem::take(&mut between)] {
                    try_want(jit, ctx, a);
                }
                addr = next;
            }
            Some(Kind::Cond(t, fall)) => {
                if after_exchange {
                    if try_want(jit, ctx, t) && depth > 1 && !ctx.walked.contains(&t) {
                        ctx.walked.push(t);
                        walk(jit, ctx, t, true, depth - 1, MAX_TARGET_INSTS);
                    }
                    // The fall-through of a Jcc is its own JIT block; keep walking it straight.
                    try_want(jit, ctx, fall);
                } else {
                    if straight_has_exchange(jit, t, ctx.bits32, &mut ctx.peek) {
                        for &a in &path[..std::mem::take(&mut between)] {
                            try_want(jit, ctx, a);
                        }
                        if try_want(jit, ctx, t) && !ctx.walked.contains(&t) {
                            ctx.walked.push(t);
                            walk(jit, ctx, t, true, MAX_DEPTH, MAX_TARGET_INSTS);
                        }
                    }
                    if between == MAX_PATH {
                        return;
                    }
                    path[between] = fall;
                    between += 1;
                }
                addr = fall;
            }
            Some(Kind::End) | None => return,
        }
    }
}

impl Jit {
    /// Whether `addr` lies in a mapped image: Wine's answer from when its page was verified.
    /// (`in_image` looks for the header, once per image: 7 ms under the translation lock in a
    /// 130 MB program, reading a page in every 64 KiB below.)
    fn prelock_image(&mut self, addr: u64) -> bool {
        exec::image(addr).unwrap_or_else(|| self.in_image(addr))
    }

    /// Whether `addr` may be translated ahead as a neighbour of `rip`.
    pub(super) fn prelock_eligible(&mut self, rip: u64, addr: u64) -> bool {
        addr != rip
            && addr & tier2::T1_HEAD == 0
            && in_reach(addr, self.cfg.bits32)
            && !self.is_exit(addr)
            && self.native_at(addr).is_none()
            && exec::verified(addr)
            && !smc::given_up(addr)
            && !self.blocks.contains_key(&addr)
            && code_avail(addr) > 0
            && self.prelock_image(addr)
    }

    /// Cheap read-only decode walk from `rip` returning up to [`MAX_WANTED`] untranslated
    /// image-code neighbours around an exchange with memory (empty outside an image, on
    /// single-step configs, or on tier-2 `T1_HEAD` keys).
    ///
    /// This is only a hint and takes no SMC protection: each returned address is translated
    /// through the normal path, which reads and write-protects its bytes itself.
    pub(super) fn prelock_wants(&mut self, rip: u64) -> Vec<u64> {
        if self.cfg.single_step || rip & tier2::T1_HEAD != 0 {
            return Vec::new();
        }
        let mut ctx = WalkCtx {
            rip,
            bits32: self.cfg.bits32,
            wanted: Vec::new(),
            walked: Vec::new(),
            win: xcopy::Window::default(),
            peek: xcopy::Window::default(),
        };
        let at = Memo::slot(rip);
        if self.prelock_none.0[at] == (rip, self.epoch) {
            return Vec::new();
        }
        walk(self, &mut ctx, rip, false, MAX_DEPTH, MAX_ROOT_INSTS);
        if !ctx.wanted.is_empty() && !self.prelock_image(rip) {
            ctx.wanted.clear();
        }
        if ctx.wanted.is_empty() {
            self.prelock_none.0[at] = (rip, self.epoch);
        }
        ctx.wanted
    }

    /// Patch direct links between `rip` (`X`) and its prelock group entries once `X` has been
    /// published, using the same guards as `tc_group` plus never linking a tier-3 `back_edge`
    /// or an inline-cache slot. Skipped if the epoch moved since the group began or if `X` is
    /// no longer in `self.blocks` (e.g. a `one_shot` block).
    pub(super) fn prelock_link(&mut self, rip: u64, group: &Group) {
        if !self.cfg.link || group.list.is_empty() || group.epoch != self.epoch {
            return;
        }
        if !self.blocks.contains_key(&rip) {
            return;
        }
        if self.prelock_slots_epoch != self.epoch {
            self.prelock_slots.clear();
            self.prelock_slots_epoch = self.epoch;
            return;
        }
        let _w = cache::WriteWindow::open();
        for m in std::iter::once(rip).chain(group.list.iter().copied()) {
            let Some(host) = self.blocks.get(&m).map(|b| b.host) else {
                continue;
            };
            let Some(slots) = self
                .prelock_slots
                .get(&m)
                .filter(|e| e.0 == host)
                .map(|(_, s)| s.clone())
            else {
                continue;
            };
            for &(off, t, _) in &slots {
                if t != rip && !group.list.contains(&t) {
                    continue;
                }
                let slot = host + off as usize;
                if self.is_exit(t) || self.ic_at(slot).is_some() {
                    continue;
                }
                if self.t2_back_edge(slot, m, t) && !self.t2_tried(t) && self.t2_head(t) {
                    continue;
                }
                if self.back_edge(slot, t) {
                    continue;
                }
                if let Some(th) = self.blocks.get(&t).map(|b| b.host)
                    && self.patch_slot(slot, t, th)
                {
                    add(LINKS, 1);
                }
            }
        }
    }
}

/// Test hook: run [`Jit::prelock_wants`] directly on `j` at `rip`.
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub fn test_wants(j: &mut Jit, rip: u64) -> Vec<u64> {
    j.prelock_wants(rip)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Map a fresh read-write page and mark it as an image for `Jit::in_image`.
    #[cfg(feature = "test-hooks")]
    fn map_code(bytes: &[u8]) -> (*mut u8, usize) {
        let len = 0x4000usize;
        // SAFETY: anonymous private mapping owned by this test and unmapped at test end.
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
        assert_ne!(p, libc::MAP_FAILED);
        assert!(bytes.len() <= len);
        // SAFETY: `bytes.len() <= len` inside the mapping above.
        unsafe {
            std::ptr::write_bytes(p.cast::<u8>(), 0xcc, len);
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), p.cast::<u8>(), bytes.len());
        }
        crate::jit::test_image(p as u64, len as u64);
        (p.cast::<u8>(), len)
    }

    #[cfg(feature = "test-hooks")]
    fn unmap_code(p: *mut u8, len: usize) {
        // SAFETY: mapping allocated by `map_code`.
        unsafe {
            libc::munmap(p.cast::<libc::c_void>(), len);
        }
    }

    #[test]
    fn only_xchg_with_memory_is_an_exchange() {
        use Kind::{Cond, End, Exchange, Jmp, Seq};
        for bits32 in [false, true] {
            for (bytes, want) in [
                (&[0x87u8, 0x01][..], Exchange(0x1002)), // xchg [rcx], eax
                (&[0x86, 0x01], Exchange(0x1002)),       // xchg [rcx], al
                (&[0x66, 0x87, 0x01], Exchange(0x1003)), // xchg [rcx], ax
                (&[0xf0, 0x87, 0x01], Exchange(0x1003)), // lock xchg [rcx], eax
                (&[0x87, 0x05, 1, 0, 0, 0], Exchange(0x1006)), // xchg [rip + 1] / [1], eax
                (&[0x87, 0xc1], Seq(0x1002)),            // xchg ecx, eax
                (&[0x91], Seq(0x1001)),                  // xchg eax, ecx
                (&[0xf0, 0x0f, 0xb1, 0x11], Seq(0x1004)), // lock cmpxchg [rcx], edx
                (&[0xf0, 0x0f, 0xc1, 0x01], Seq(0x1004)), // lock xadd [rcx], eax
                (&[0x8b, 0x87, 0, 0, 0, 0], Seq(0x1006)), // mov eax, [rdi]
                (&[0x74, 0x10], Cond(0x1012, 0x1002)),   // je
                (&[0xeb, 0x10], Jmp(0x1012)),            // jmp
                (&[0xe8, 0, 0, 0, 0], End),              // call
                (&[0xc3], End),                          // ret
            ] {
                assert_eq!(
                    classify(bytes, 0x1000, bits32),
                    Some(want),
                    "{bytes:x?} {bits32}"
                );
            }
        }
        // xchg [r9], r8 with its REX prefix (64-bit only)
        assert_eq!(
            classify(&[0x4d, 0x87, 0x01], 0x1000, false),
            Some(Exchange(0x1003))
        );
        assert_eq!(classify(&[0xfe, 0xff], 0x1000, false), None);
    }

    #[cfg(feature = "test-hooks")]
    #[test]
    fn wants_finds_xchg_mem_but_not_xchg_reg_or_lock_cmpxchg() {
        use crate::jit::Config;
        // Layout:
        //   0x00: test eax, eax (85 c0)
        //   0x02: je +0x0e -> 0x12 (74 0e)
        //   0x04: ret (c3)
        //   0x12: xchg [rcx], eax (87 01)
        //   0x14: test eax, eax (85 c0)
        //   0x16: je +0x08 -> 0x20 (74 08)
        //   0x18: ret (c3)
        //   0x20: ret (c3)
        let mut buf = [0x90u8; 0x30];
        buf[0x00..0x05].copy_from_slice(&[0x85, 0xc0, 0x74, 0x0e, 0xc3]);
        buf[0x12..0x19].copy_from_slice(&[0x87, 0x01, 0x85, 0xc0, 0x74, 0x08, 0xc3]);
        buf[0x20] = 0xc3;

        let (p, len) = map_code(&buf);
        let base = p as u64;
        let mut j = Jit::new(Config {
            prelock: true,
            ..Config::default()
        });
        let w = j.prelock_wants(base);
        assert_eq!(w, vec![base + 0x12, base + 0x20, base + 0x18]);

        // Replace `xchg [rcx], eax` with `xchg ecx, eax` (87 c1): no exchange -> empty.
        // SAFETY: writable test mapping.
        unsafe {
            *p.add(0x13) = 0xc1;
        }
        assert!(j.prelock_wants(base).is_empty());

        // Replace with `lock cmpxchg [rcx], edx` (f0 0f b1 11) followed by `test; je; ret`:
        // 0x12: f0 0f b1 11 (4B) -> 0x16: 74 08 -> 0x20, fall-through 0x18: c3.
        let lock_seq = [0xf0, 0x0f, 0xb1, 0x11, 0x74, 0x08, 0xc3];
        // SAFETY: writable test mapping.
        unsafe {
            std::ptr::copy_nonoverlapping(lock_seq.as_ptr(), p.add(0x12), lock_seq.len());
        }
        let mut j = Jit::new(Config {
            prelock: true,
            ..Config::default()
        });
        assert!(j.prelock_wants(base).is_empty());

        unmap_code(p, len);
    }
}

//! SPIN-THREADS (`Config::spinwait`, `VMMATE_X86_SPINWAIT`): guest busy-waits that
//! burn a host core.
//!
//! Some workloads wait for their workers with a loop that only reads memory and has no PAUSE, no
//! Sleep and no yield. On Windows that costs one core of many equal ones. On Apple Silicon the
//! spinning thread keeps a P-core, so the workers it waits for run on E-cores (half their time in our per-thread counts) and
//! finish later, which makes the spin longer still; and on a fanless Mac the spin's power comes
//! out of the render thread's clock.
//!
//! A **poll loop** is a back edge to a translation's own entry whose body, a straight line of at
//! most [`BODY_MAX`] instructions with at most one direct call into a store-free leaf function
//! ([`leaf`]), reads memory, stores nothing (but the call's return address), takes no lock, and
//! keeps no register state from one iteration to the next that it also changes: no induction
//! variable, so it is not a scan or a bounded spin, and only another thread's write ends it.
//! The translator calls [`helper_spinwait`] at each entry of such a loop. The helper lets the loop
//! spin [`Params::spin_ns`] of each continuous wait as before, then sleeps
//! [`Params::sleep_us`] per iteration (a yield with 0), so the core goes idle and the scheduler
//! moves the workers onto it. A wait shorter than the spin threshold is not slowed at all.
//!
//! Loops are found where a translation starts ([`Jit::spin_head`], memoized) and in the bytes
//! after it ([`scan`]), so blocks, regions and units stop at a head and the head's own
//! translation carries the call. Such a translation is never saved by the persistent cache
//! (its decision reads the callee's bytes, which its hash does not cover).

use std::cell::Cell;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use crate::decode::{Inst, NO_REG, Op, Operand};

/// Instructions in a loop body at most (the call counts one; the callee has its own budget).
pub(crate) const BODY_MAX: usize = 16;
/// Instructions of a callee at most.
pub(crate) const LEAF_MAX: usize = 48;
/// Bytes after a translation's entry looked through for short backward branches ([`scan`]).
pub(crate) const SCAN_BYTES: usize = 512;

/// Bit of the flags in a register mask (GPRs are bits 0..15).
const FLAGS: u32 = 1 << 16;
const RSP: u32 = 1 << 4;
/// KUSER_SHARED_DATA (tick count, interrupt and system time).
const KUSER: i64 = 0x7ffe_0000;

/// What a loop body or a leaf reads before writing (`live`), writes on every path (`must`)
/// and on some path (`may`), and whether it reads memory.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Summary {
    pub live: u32,
    pub must: u32,
    pub may: u32,
    pub load: bool,
}

fn gpr_bit(n: u8) -> u32 {
    if n < 16 { 1 << n } else { 0 }
}

fn addr_regs(o: &Operand) -> u32 {
    match o {
        Operand::Mem(m) => {
            (if m.base != NO_REG { gpr_bit(m.base) } else { 0 })
                | (if m.index != NO_REG {
                    gpr_bit(m.index)
                } else {
                    0
                })
        }
        _ => 0,
    }
}

/// (registers read, registers written, of those fully written, a memory read) of an operand used
/// as a source.
fn src(o: &Operand) -> Option<(u32, bool)> {
    match *o {
        Operand::None | Operand::Imm(_) => Some((0, false)),
        Operand::Gpr { num, .. } => Some((gpr_bit(num), false)),
        Operand::High8(n) => Some((gpr_bit(n), false)),
        // (a read of KUSER_SHARED_DATA's page is a clock: a deadline loop, not a wait)
        Operand::Mem(m)
            if m.base == NO_REG
                && m.index == NO_REG
                && (KUSER..KUSER + 0x1000).contains(&m.disp) =>
        {
            None
        }
        Operand::Mem(_) => Some((addr_regs(o), true)),
        Operand::Xmm(_) | Operand::Mmx(_) => None,
    }
}

/// A register destination: (read for a partial write, written, fully written). Memory or vector
/// destinations are not allowed.
fn dst(o: &Operand) -> Option<(u32, u32, u32)> {
    match *o {
        Operand::Gpr { num, size } => {
            // (a 32-bit write zero-extends in 64-bit code: full in both modes)
            let b = gpr_bit(num);
            let full = size == 8 || size == 4;
            Some((if full { 0 } else { b }, b, if full { b } else { 0 }))
        }
        Operand::High8(n) => {
            let b = gpr_bit(n);
            Some((b, b, 0))
        }
        _ => None,
    }
}

/// One instruction's effect: (reads, writes, full writes, memory read), or None where a poll
/// loop may not have it (a store, a lock, anything but plain integer reads and compares).
/// Branches, calls and returns are the callers'.
pub(crate) fn rw(i: &Inst) -> Option<(u32, u32, u32, bool)> {
    if i.lock {
        return None;
    }
    let [a, b, _] = &i.ops;
    match i.op {
        Op::Nop | Op::Pause => Some((0, 0, 0, false)),
        Op::Mov | Op::Movzx | Op::Movsx | Op::Movsxd => {
            let (pr, w, f) = dst(a)?;
            let (r, l) = src(b)?;
            Some((pr | r, w, f, l))
        }
        Op::Lea => {
            let (pr, w, f) = dst(a)?;
            Some((pr | addr_regs(b), w, f, false))
        }
        Op::Cmp | Op::Test | Op::Bt => {
            let (ra, la) = src(a)?;
            let (rb, lb) = src(b)?;
            Some((ra | rb, FLAGS, FLAGS, la || lb))
        }
        Op::Add | Op::Or | Op::And | Op::Sub | Op::Xor => {
            let (pr, w, f) = dst(a)?;
            let (rb, lb) = src(b)?;
            // XOR r, r and SUB r, r: a zero, whatever r held
            let zero = matches!(i.op, Op::Xor | Op::Sub) && a == b;
            let r = if zero { pr } else { w | rb };
            Some((r, w | FLAGS, f | FLAGS, lb))
        }
        Op::Inc | Op::Dec | Op::Neg => {
            let (_, w, f) = dst(a)?;
            // (INC/DEC keep CF: they read the flags too)
            let fr = if i.op == Op::Neg { 0 } else { FLAGS };
            Some((
                w | fr,
                w | FLAGS,
                f | if fr == 0 { FLAGS } else { 0 },
                false,
            ))
        }
        Op::Not => {
            let (_, w, f) = dst(a)?;
            Some((w, w, f, false))
        }
        Op::Setcc => {
            let (pr, w, f) = dst(a)?;
            Some((pr | FLAGS, w, f, false))
        }
        Op::Cmov => {
            let (_, w, _) = dst(a)?;
            let (rb, lb) = src(b)?;
            Some((w | rb | FLAGS, w, 0, lb))
        }
        _ => None,
    }
}

/// A leaf's instruction with what it reads, writes and defines, and its successors' indexes.
type Node = (Inst, u32, u32, u32, [Option<usize>; 2]);

/// A store-free leaf function at `entry`: every path ends in a plain RET, no call, no indirect
/// jump, no stack-pointer write, at most [`LEAF_MAX`] instructions. Its registers live at the
/// entry, those every path writes before returning, those some path writes.
pub(crate) fn leaf(entry: u64, read: &mut impl FnMut(u64) -> Option<Inst>) -> Option<Summary> {
    let mut at: Vec<u64> = Vec::new();
    let mut node: Vec<Node> = Vec::new();
    let mut work = vec![entry];
    let mut load = false;
    let idx = |at: &Vec<u64>, a: u64| at.iter().position(|&x| x == a);
    while let Some(a) = work.pop() {
        if idx(&at, a).is_some() {
            continue;
        }
        if at.len() >= LEAF_MAX {
            return None;
        }
        let i = read(a)?;
        let next = a + i.len as u64;
        let (r, w, f) = match i.op {
            Op::Ret => {
                if !matches!(i.ops[0], Operand::None | Operand::Imm(0)) || i.lock {
                    return None;
                }
                (0, 0, 0)
            }
            Op::Jcc => {
                work.push(i.target);
                work.push(next);
                (FLAGS, 0, 0)
            }
            Op::Jmp => {
                work.push(i.target);
                (0, 0, 0)
            }
            _ => {
                let (r, w, f, l) = rw(&i)?;
                if w & RSP != 0 {
                    return None;
                }
                load |= l;
                work.push(next);
                (r, w, f)
            }
        };
        at.push(a);
        node.push((i, r, w, f, [None, None]));
    }
    // successors by index
    for k in 0..node.len() {
        let (i, ..) = node[k];
        let next = at[k] + i.len as u64;
        node[k].4 = match i.op {
            Op::Ret => [None, None],
            Op::Jcc => [idx(&at, next), idx(&at, i.target)],
            Op::Jmp => [idx(&at, i.target), None],
            _ => [idx(&at, next), None],
        };
    }
    let n = node.len();
    // liveness, backward to a fixed point (a return: nothing live after it in the callee)
    let mut live_in = vec![0u32; n];
    loop {
        let mut changed = false;
        for k in (0..n).rev() {
            let (_, r, _, f, s) = node[k];
            let out = s.iter().flatten().fold(0, |m, &x| m | live_in[x]);
            let v = r | (out & !f);
            if v != live_in[k] {
                live_in[k] = v;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    // registers fully written on every path from the entry, forward to a fixed point
    let mut def_in = vec![u32::MAX; n];
    def_in[0] = 0;
    loop {
        let mut changed = false;
        for k in 0..n {
            let (_, _, _, f, s) = node[k];
            let out = def_in[k] | f;
            for &x in s.iter().flatten() {
                if x != 0 && def_in[x] & out != def_in[x] {
                    def_in[x] &= out;
                    changed = true;
                }
            }
        }
        if !changed {
            break;
        }
    }
    let must = (0..n)
        .filter(|&k| node[k].0.op == Op::Ret)
        .fold(u32::MAX, |m, k| m & def_in[k]);
    Some(Summary {
        live: live_in[0],
        must: if must == u32::MAX { 0 } else { must },
        may: node.iter().fold(0, |m, x| m | x.2),
        load,
    })
}

/// Is `head` a poll loop's entry (module docs)? `read` decodes the instruction at an address
/// (None: unreadable or undecodable).
#[cfg(test)]
pub(crate) fn poll_loop(head: u64, read: &mut impl FnMut(u64) -> Option<Inst>) -> bool {
    poll_key(head, read).is_some()
}

/// Loads a [`Key`] keeps at most.
pub(crate) const KEY_LOADS: usize = 4;

/// What one wait at a poll loop's head reads that the loop itself cannot change: the GPRs its
/// body never writes (`keep`) and up to [`KEY_LOADS`] loads it makes before its first side exit
/// or call from registers it has not written yet. A loop that spans several translations (a side
/// exit or a call ends a block) is entered through a link on every iteration, as it is from an
/// enclosing loop that does work between entries (e.g. a path scanner that re-enters its head
/// once per character): only a change of these values tells the two
/// apart. The helper compares them at each entry ([`signature_watch`]); a change begins another wait.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Key {
    pub keep: u32,
    pub loads: [Option<crate::decode::Mem>; KEY_LOADS],
}

/// [`poll_loop`], with the loop's [`Key`].
pub(crate) fn poll_key(head: u64, read: &mut impl FnMut(u64) -> Option<Inst>) -> Option<Key> {
    let mut a = head;
    let (mut live, mut def, mut wr, mut load) = (0u32, 0u32, 0u32, false);
    let mut calls = 0;
    let mut exits: Vec<u64> = Vec::new();
    let mut key = Key::default();
    let mut n = 0;
    for _ in 0..BODY_MAX {
        let i = read(a)?;
        if i.lock {
            return None;
        }
        let next = a + i.len as u64;
        match i.op {
            Op::Jcc | Op::Jmp if i.target == head => {
                if i.op == Op::Jcc {
                    live |= FLAGS & !def;
                }
                // side exits leave the body (none lands inside it)
                key.keep = 0xffff & !wr;
                return (load && live & wr == 0 && exits.iter().all(|&t| t < head || t > a))
                    .then_some(key);
            }
            Op::Jcc => {
                live |= FLAGS & !def;
                exits.push(i.target);
            }
            Op::Call => {
                calls += 1;
                if calls > 1 || i.target == head {
                    return None;
                }
                let s = leaf(i.target, read)?;
                live |= s.live & !def;
                def |= s.must;
                wr |= s.may;
                load |= s.load;
            }
            _ => {
                let (r, w, f, l) = rw(&i)?;
                if w & RSP != 0 {
                    return None;
                }
                if l && exits.is_empty() && calls == 0 && n < KEY_LOADS {
                    for o in &i.ops {
                        if let Operand::Mem(m) = *o
                            && m.size != 0
                            && m.seg == crate::decode::Seg::None
                            && addr_regs(o) & wr == 0
                        {
                            key.loads[n] = Some(m);
                            n += 1;
                            break;
                        }
                    }
                }
                live |= r & !def;
                def |= f;
                wr |= w;
                load |= l;
            }
        }
        a = next;
    }
    None
}

/// The loops' keys by head (the translator's [`set_key`]), for the helper.
static KEYS: std::sync::RwLock<Option<std::collections::HashMap<u64, Key>>> =
    std::sync::RwLock::new(None);

/// Moves on when a recorded key changes or goes (code replaced at a head, the map cleared):
/// threads' cached keys are read again.
static KEY_GEN: AtomicU64 = AtomicU64::new(1);

/// Record (or, with None, forget) the key of the poll loop at `head`.
pub(crate) fn set_key(head: u64, key: Option<Key>) {
    let mut m = KEYS.write().unwrap_or_else(|e| e.into_inner());
    let m = m.get_or_insert_with(Default::default);
    let changed = match key {
        Some(k) => {
            let full = m.len() >= 1 << 16;
            if full {
                m.clear();
            }
            m.insert(head, k).is_some_and(|old| old != k) || full
        }
        None => m.remove(&head).is_some(),
    };
    if changed {
        KEY_GEN.fetch_add(1, Relaxed);
    }
}

thread_local! {
    /// The thread's last head, the key generation it was read in, and its key.
    static LAST: Cell<(u64, u64, Key)> =
        const { Cell::new((0, 0, Key { keep: 0, loads: [None; KEY_LOADS] })) };
    /// A page a key's load found unreadable (+1; 0: none): not probed again for this head.
    static BAD_PAGE: Cell<u64> = const { Cell::new(0) };
}

/// The key of the poll loop at `head`: recorded by the translator, or (a map cleared since)
/// found again from the guest code and recorded.
fn key_of(head: u64, bits32: bool) -> Key {
    let generation = KEY_GEN.load(Relaxed);
    let (h, g, k) = LAST.with(Cell::get);
    if h == head && g == generation {
        return k;
    }
    BAD_PAGE.with(|c| c.set(0));
    let known = KEYS
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .and_then(|m| m.get(&head).copied());
    let k = match known {
        Some(k) => k,
        None => {
            let k = poll_key(head, &mut |x| guest_inst(x, bits32)).unwrap_or_default();
            add_key(head, k)
        }
    };
    // (the generation read before the map: a change after it makes the next entry read again;
    // row 128 G1)
    LAST.with(|c| c.set((head, generation, k)));
    k
}

/// A key found again by the helper: recorded only where the translator has recorded none
/// meanwhile (its key, of the code there now, wins; row 128 G2). Returns the head's key.
fn add_key(head: u64, k: Key) -> Key {
    let mut m = KEYS.write().unwrap_or_else(|e| e.into_inner());
    let m = m.get_or_insert_with(Default::default);
    if m.len() >= 1 << 16 && !m.contains_key(&head) {
        return k;
    }
    *m.entry(head).or_insert(k)
}

/// Loops whose wait reached [`VALVE_NS`]: they never back off again (a
/// loop whose waits keep reaching the valve stalled 100 ms in each).
static LATCHED: std::sync::RwLock<Option<std::collections::HashSet<u64>>> =
    std::sync::RwLock::new(None);

pub(crate) fn latch(head: u64) {
    let mut s = LATCHED.write().unwrap_or_else(|e| e.into_inner());
    let s = s.get_or_insert_with(Default::default);
    if s.len() < 1 << 12 {
        s.insert(head);
    }
}

pub(crate) fn latched(head: u64) -> bool {
    LATCHED
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .is_some_and(|s| s.contains(&head))
}

/// The values a wait at a loop with key `k` keeps (FNV-1a over the kept registers and the
/// loads' values; an unreadable load counts as a value of its own), and the address and first
/// byte of the first load it could read (SPIN-PARK watches that byte). Reads are probed first and
/// go through [`super::xcopy`], as the translator's do: a fault ends the read, never the thread.
pub(crate) fn signature_watch(gpr: &[u64; 16], bits32: bool, k: &Key) -> (u64, Option<(u64, u8)>) {
    let mut watch = None;
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    let mut mix = |v: u64| {
        h = (h ^ v).wrapping_mul(0x0000_0100_0000_01b3);
    };
    for (r, &v) in gpr.iter().enumerate() {
        if k.keep >> r & 1 != 0 {
            mix(v);
        }
    }
    for m in k.loads.iter().flatten() {
        let reg = |n: u8| if n < 16 { gpr[n as usize] } else { 0 };
        let mut at = reg(m.base)
            .wrapping_add(reg(m.index) << m.scale)
            .wrapping_add(m.disp as u64);
        if bits32 || m.addr32 {
            at &= 0xffff_ffff;
        }
        let mut b = [0u8; 8];
        let n = (m.size as usize).min(8);
        let page = (at >> 12) + 1;
        if BAD_PAGE.with(Cell::get) != page
            && super::code_avail(at) >= n
            && super::xcopy::copy(&mut b[..n], at)
        {
            mix(u64::from_le_bytes(b));
            if watch.is_none() && n > 0 {
                watch = Some((at, b[0]));
            }
        } else {
            // (row 124 L3: an unreadable page is asked about once, not at every entry)
            BAD_PAGE.with(|c| c.set(page));
            mix(!0);
        }
    }
    (h, watch)
}

/// Targets of short backward branches in `bytes` (guest code from `base`) that land at or after
/// `base` and after the translation's entry `entry`: candidates for [`poll_loop`], bytes that
/// only look like a branch included (the analysis decodes from the target).
pub(crate) fn scan(bytes: &[u8], base: u64, entry: u64) -> Vec<u64> {
    let mut v = Vec::new();
    for p in 0..bytes.len() {
        let t = match bytes[p] {
            0x70..=0x7f | 0xeb if p + 2 <= bytes.len() => {
                let rel = bytes[p + 1] as i8 as i64;
                (rel < 0).then(|| (base + p as u64 + 2).wrapping_add(rel as u64))
            }
            0x0f if p + 6 <= bytes.len() && (0x80..=0x8f).contains(&bytes[p + 1]) => {
                let rel =
                    i32::from_le_bytes([bytes[p + 2], bytes[p + 3], bytes[p + 4], bytes[p + 5]])
                        as i64;
                ((-256..0).contains(&rel)).then(|| (base + p as u64 + 6).wrapping_add(rel as u64))
            }
            _ => None,
        };
        if let Some(t) = t
            && t > entry
            && t >= base
            && !v.contains(&t)
        {
            v.push(t);
        }
    }
    v
}

/// The guest instruction at `a` as the translator decodes it (None: unreadable or undecodable).
pub(crate) fn guest_inst(a: u64, bits32: bool) -> Option<Inst> {
    let avail = super::code_avail(a);
    if avail == 0 {
        return None;
    }
    let mut buf = [0u8; 16];
    if !super::xcopy::copy(&mut buf[..avail], a) {
        return None;
    }
    crate::decode::decode_mode(&buf[..avail], a, bits32).ok()
}

/// Up to [`SCAN_BYTES`] of guest code from `a`: to the end of its page, and on into each next
/// page only when [`super::code_avail`] finds it readable (xcopy's contract: a guard page is
/// never touched, and a page is probed before the copy reaches it); none when the copy faults.
pub(crate) fn guest_bytes(a: u64) -> Vec<u8> {
    let mut n = ((a | 0xfff) + 1 - a) as usize;
    while n < SCAN_BYTES && super::code_avail(a + n as u64) != 0 {
        n += 0x1000;
    }
    let mut b = vec![0u8; n.min(SCAN_BYTES)];
    if super::xcopy::copy(&mut b, a) {
        b
    } else {
        Vec::new()
    }
}

// ---- the helper's policy ----

/// The helper's thresholds (`VMMATE_X86_SPINWAIT_US`, `VMMATE_X86_SPINWAIT_SLEEP_US`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Params {
    /// How long a continuous wait spins before it backs off.
    pub spin_ns: u64,
    /// Each backed-off iteration sleeps this long (0: yields instead).
    pub sleep_us: u64,
}

impl Params {
    pub const DEFAULT: Params = Params {
        spin_ns: 50_000,
        sleep_us: 20,
    };
    /// A pause longer than this between two entries ends the wait (another one begins).
    fn gap_ns(self) -> u64 {
        (self.sleep_us * 1000 * 8).max(500_000)
    }
}

static SPIN_NS: AtomicU64 = AtomicU64::new(Params::DEFAULT.spin_ns);
static SLEEP_US: AtomicU64 = AtomicU64::new(Params::DEFAULT.sleep_us);

/// Set the helper's thresholds (xtajit, from the environment).
pub fn set_params(p: Params) {
    SPIN_NS.store(p.spin_ns, Relaxed);
    SLEEP_US.store(p.sleep_us.min(10_000), Relaxed);
}

pub fn params() -> Params {
    Params {
        spin_ns: SPIN_NS.load(Relaxed),
        sleep_us: SLEEP_US.load(Relaxed),
    }
}

/// The helper's parameters from the environment's values (unset or unparsable: the default).
pub fn params_from(spin_us: Option<&str>, sleep_us: Option<&str>) -> Params {
    let num = |v: Option<&str>| v.and_then(|s| s.trim().parse::<u64>().ok());
    Params {
        spin_ns: num(spin_us).map_or(Params::DEFAULT.spin_ns, |u| u.min(1_000_000) * 1000),
        sleep_us: num(sleep_us).map_or(Params::DEFAULT.sleep_us, |u| u.min(10_000)),
    }
}

/// A thread's current wait: the loop, the values it keeps ([`signature_watch`]), when it began, its
/// last entry, and whether it backed off.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Wait {
    pub rip: u64,
    pub sig: u64,
    pub first: u64,
    pub last: u64,
    pub backed: bool,
    /// Past [`VALVE_NS`]: this wait spins again until it ends.
    pub valved: bool,
    /// SPIN-PARK: this wait has waited in WFE ([`PACE_NS`]).
    pub paced: bool,
}

/// A wait that backed off this long stops backing off (spins as without the switch) and is
/// logged: a sleep there must never be the reason a wait does not end.
pub(crate) const VALVE_NS: u64 = 100_000_000;
/// `VMMATE_X86_SPINWAIT_LOG=1`: log every poll-loop head when it is found.
pub static LOG: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// Waits that reached [`VALVE_NS`] (the first few are logged with their RIP).
pub static SPIN_VALVES: AtomicU64 = AtomicU64::new(0);

/// What the helper does at an entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Act {
    /// The wait began here.
    Begin,
    /// Still within the spin threshold.
    Spin,
    /// Past it: sleep (or yield).
    Back,
    /// Backed off [`VALVE_NS`]: spin from now on, and say so.
    Valve,
}

/// One loop entry at `now` (ns) with the values the loop keeps (`sig`): the thread's wait after
/// it, and what to do. Another loop, other kept values or a pause begins another wait.
pub(crate) fn step(w: Wait, rip: u64, sig: u64, now: u64, p: Params) -> (Wait, Act) {
    if w.rip != rip || w.sig != sig || w.last == 0 || now.saturating_sub(w.last) > p.gap_ns() {
        return (
            Wait {
                rip,
                sig,
                first: now,
                last: now,
                backed: false,
                valved: false,
                paced: false,
            },
            Act::Begin,
        );
    }
    let w = Wait { last: now, ..w };
    if now - w.first < p.spin_ns || w.valved {
        (w, Act::Spin)
    } else if now - w.first >= p.spin_ns + VALVE_NS {
        (Wait { valved: true, ..w }, Act::Valve)
    } else {
        (w, Act::Back)
    }
}

/// SPIN-PARK (`VMMATE_SPIN_PARK`, on unless `0` or `yield`; xtajit sets it): a wait
/// that has spun [`PACE_NS`] waits at each later entry of its spin phase in WFE with the monitor
/// on its loop's first load ([`super::xcopy::watch`]: Linux arm64's `smp_cond_load`, FEX's
/// PAUSE as WFE). The loop then notices a release as soon as before (83 ns p50 on the M2, as a
/// plain spin) while its core idles instead of running the poll at IPC 3.9 (that spin's
/// power is what held the P cluster at 1.55 GHz). Back-offs sleep on the thread's kqueue
/// `NOTE_CRITICAL` timer instead of a coalesced `nanosleep` ([`back_off`]).
pub static SPIN_PARK: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// SPIN-PARK: a wait spins this long before it waits in WFE (short waits stay a plain spin, as
/// Linux's `smp_cond_load` spins first).
pub(crate) const PACE_NS: u64 = 2_000;
/// Waits that waited in WFE.
pub static SPIN_PACED: AtomicU64 = AtomicU64::new(0);

/// SPIN-PARK's switch from `VMMATE_SPIN_PARK`: on unless `0`, `off` or `yield` (the NT half
/// alone).
pub fn spin_park_from(v: Option<&str>) -> bool {
    !v.map(str::trim)
        .is_some_and(|s| s == "0" || s.eq_ignore_ascii_case("off") || s == "yield")
}

/// WFE ends within the event stream's period here (16 waits on a byte nobody writes: the median
/// under 5 us and the 13th under 200 us; the M2 takes 1.3 us). Without an event stream a WFE would
/// last until the next interrupt, so SPIN-PARK's pacing stays off. Measured at the first paced
/// entry (three tries); a failed verdict is measured again a second later (`now`: [`now_ns`]), so
/// preemption under load cannot turn pacing off for the process's life.
fn pace_ok(now: u64) -> bool {
    match PACE.load(Relaxed) {
        PACE_ON => return true,
        PACE_OFF if now < PACE_RETRY.load(Relaxed) => return false,
        _ => {}
    }
    if !cfg!(all(target_arch = "aarch64", target_os = "macos")) {
        PACE_RETRY.store(u64::MAX, Relaxed);
        PACE.store(PACE_OFF, Relaxed);
        return false;
    }
    static BYTE: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);
    let ok = (0..3).any(|_| {
        let mut t = [0u64; 16];
        for x in &mut t {
            let s = std::time::Instant::now();
            super::xcopy::watch(BYTE.as_ptr() as u64, 0);
            *x = s.elapsed().as_nanos() as u64;
        }
        t.sort_unstable();
        t[12] < 200_000 && t[8] < 5_000
    });
    if !ok {
        PACE_RETRY.store(now.saturating_add(1_000_000_000), Relaxed);
    }
    PACE.store(if ok { PACE_ON } else { PACE_OFF }, Relaxed);
    ok
}

/// [`pace_ok`]'s last verdict (`pace` on the stats line) and when a failed one is retried (ns).
static PACE: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);
static PACE_RETRY: AtomicU64 = AtomicU64::new(0);
const PACE_ON: u8 = 1;
const PACE_OFF: u8 = 2;

/// Whether a spinning entry of wait `w` at `now` waits in WFE: past [`PACE_NS`], and never for
/// a valved or latched wait, which must spin as without the switch.
fn paces(w: &Wait, now: u64) -> bool {
    !w.valved && now - w.first >= PACE_NS
}

/// A back-off's sleep of `us`: with SPIN-PARK on macOS the thread's kqueue `NOTE_CRITICAL` timer
/// (20 us sleeps: 26.5 us p50 against `nanosleep`'s 34.4 us at load 20 on the M2), else std's.
fn back_off(us: u64) {
    #[cfg(target_os = "macos")]
    if SPIN_PARK.load(Relaxed) && kq_sleep(us) {
        return;
    }
    std::thread::sleep(std::time::Duration::from_micros(us));
}

/// Sleeps `us` on the calling thread's kqueue timer (opened on first use, closed at thread exit);
/// false without one.
#[cfg(target_os = "macos")]
fn kq_sleep(us: u64) -> bool {
    struct Kq(i32);
    impl Drop for Kq {
        fn drop(&mut self) {
            if self.0 >= 0 {
                // SAFETY: our own descriptor.
                unsafe { libc::close(self.0) };
            }
        }
    }
    thread_local! {
        // SAFETY: plain libc call.
        static KQ: Kq = Kq(unsafe { libc::kqueue() });
    }
    KQ.try_with(|k| {
        if k.0 < 0 {
            return false;
        }
        let ev = libc::kevent {
            ident: 1,
            filter: libc::EVFILT_TIMER,
            flags: libc::EV_ADD | libc::EV_ONESHOT,
            fflags: libc::NOTE_USECONDS | libc::NOTE_CRITICAL,
            data: us.min(10_000) as isize,
            udata: std::ptr::null_mut(),
        };
        // SAFETY: an all-zero kevent is a valid out value.
        let mut out: libc::kevent = unsafe { std::mem::zeroed() };
        // SAFETY: one change and one event slot, both ours; an EINTR ends the sleep early, which
        // the wait loop's next entry tolerates as any short sleep.
        let r = unsafe { libc::kevent(k.0, &ev, 1, &mut out, 1, std::ptr::null()) };
        r >= 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR)
    })
    .unwrap_or(false)
}

/// Poll loops found (translations that call the helper).
pub static SPIN_LOOPS: AtomicU64 = AtomicU64::new(0);
/// Waits begun, waits that backed off, back-offs, and ns spent in them.
pub static SPIN_WAITS: AtomicU64 = AtomicU64::new(0);
pub static SPIN_LONG: AtomicU64 = AtomicU64::new(0);
pub static SPIN_BACKOFFS: AtomicU64 = AtomicU64::new(0);
pub static SPIN_BACKOFF_NS: AtomicU64 = AtomicU64::new(0);

thread_local! {
    static WAIT: Cell<Wait> = const {
        Cell::new(Wait {
            rip: 0,
            sig: 0,
            first: 0,
            last: 0,
            backed: false,
            valved: false,
            paced: false,
        })
    };
}

fn now_ns() -> u64 {
    static BASE: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    // (+1: 0 is "no wait yet")
    BASE.get_or_init(std::time::Instant::now)
        .elapsed()
        .as_nanos() as u64
        + 1
}

/// Called at each entry of a poll loop (`HostSlot::SpinWait`, the guest state stored).
pub(crate) extern "C" fn helper_spinwait(st: *mut crate::CpuState, rip: u64) -> u64 {
    let p = params();
    // SAFETY: the guest state the generated code stored, read before the guest goes on.
    let bits32 = unsafe { (*st).bits32 != 0 };
    // SAFETY: as above.
    let (sig, watch) = unsafe { signature_watch(&(*st).gpr, bits32, &key_of(rip, bits32)) };
    let now = now_ns();
    let (mut w, act) = step(WAIT.with(Cell::get), rip, sig, now, p);
    match act {
        Act::Begin => {
            SPIN_WAITS.fetch_add(1, Relaxed);
        }
        Act::Spin => {
            if let Some((at, byte)) = watch
                && paces(&w, now)
                && SPIN_PARK.load(Relaxed)
                && pace_ok(now)
            {
                if !w.paced {
                    SPIN_PACED.fetch_add(1, Relaxed);
                    w.paced = true;
                }
                super::xcopy::watch(at, byte);
            }
        }
        Act::Valve => {
            latch(rip);
            if SPIN_VALVES.fetch_add(1, Relaxed) < 8 {
                eprintln!(
                    "vmmate-x86: spinwait: the wait at {rip:#x} backed off {} ms; this loop spins from now on",
                    (now - w.first) / 1_000_000
                );
            }
        }
        Act::Back if latched(rip) => {
            // (a latched loop: spins as without the switch; the rest of this wait skips the look-up)
            WAIT.with(|c| c.set(Wait { valved: true, ..w }));
            return 0;
        }
        Act::Back => {
            if !w.backed {
                SPIN_LONG.fetch_add(1, Relaxed);
            }
            if p.sleep_us == 0 {
                std::thread::yield_now();
            } else {
                back_off(p.sleep_us);
            }
            let after = now_ns();
            SPIN_BACKOFFS.fetch_add(1, Relaxed);
            SPIN_BACKOFF_NS.fetch_add(after - now, Relaxed);
            WAIT.with(|c| {
                c.set(Wait {
                    last: after,
                    backed: true,
                    ..w
                })
            });
            return 0;
        }
    }
    WAIT.with(|c| c.set(w));
    0
}

/// The counters as one line (`VMMATE_X86_STATS`).
pub fn stats_line() -> String {
    format!(
        "spinwait: loops {} waits {} long {} backoffs {} backoff_ms {} valves {} paced {} pace {}",
        SPIN_LOOPS.load(Relaxed),
        SPIN_WAITS.load(Relaxed),
        SPIN_LONG.load(Relaxed),
        SPIN_BACKOFFS.load(Relaxed),
        SPIN_BACKOFF_NS.load(Relaxed) / 1_000_000,
        SPIN_VALVES.load(Relaxed),
        SPIN_PACED.load(Relaxed),
        match PACE.load(Relaxed) {
            PACE_ON => "on",
            PACE_OFF => "off",
            _ => "-",
        }
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decode::decode_mode;

    /// Guest bytes at 0x1000 (and a callee at 0x1100), decoded as the translator would.
    fn reader(code: &[(u64, &[u8])], m32: bool) -> impl FnMut(u64) -> Option<Inst> {
        let mut mem = vec![0xccu8; 0x400];
        for (at, b) in code {
            let o = (*at - 0x1000) as usize;
            mem[o..o + b.len()].copy_from_slice(b);
        }
        move |a: u64| {
            let o = a.checked_sub(0x1000)? as usize;
            let end = (o + 15).min(mem.len());
            decode_mode(mem.get(o..end)?, a, m32).ok()
        }
    }

    fn is_poll(code: &[(u64, &[u8])], m32: bool) -> bool {
        poll_loop(0x1000, &mut reader(code, m32))
    }

    use crate::testkit::{self, Case, Snap};
    use std::sync::atomic::{AtomicU8, Ordering::Release};
    use std::time::{Duration, Instant};

    /// `src` (AT&T, from `_p:` on), assembled for either mode.
    fn text(src: &str, m32: bool) -> testkit::Object {
        let mode = if m32 { ".code32\n" } else { "" };
        testkit::assemble(&format!("{mode}{src}\n_e:\n")).expect("assemble")
    }

    /// Is the loop at the start of `src` a poll loop? The function it calls, if any, is at `_f`.
    fn polls(src: &str, m32: bool) -> bool {
        let o = text(src, m32);
        let f = if src.contains("_f:") {
            o.sym("f")
        } else {
            o.text.len()
        };
        is_poll(
            &[(0x1000, &o.text[..f]), (0x1000 + f as u64, &o.text[f..])],
            m32,
        )
    }

    #[test]
    fn waits_for_a_flag_or_an_answer_are_poll_loops() {
        for (m32, src) in [
            // a bit of a status byte
            (
                false,
                "_p:\n1: movzbl 0x21(%r14), %edx\npause\ntest $0x10, %dl\nje 1b",
            ),
            // a ticket's turn
            (true, "_p:\n1: mov 0x2c(%edi), %ecx\ncmp %ebx, %ecx\njne 1b"),
            // a function: is the queue's read position its write position?
            (
                false,
                "_p:\n1: pause\nlea 0x40(%r15), %rcx\ncall 2f\ntest %al, %al\njne 1b\nret\n\
                 _f:\n2: xor %eax, %eax\nmov (%rcx), %rdx\ncmp 8(%rcx), %rdx\nsete %al\nret",
            ),
            // a function: are all jobs done, or has one failed?
            (
                true,
                "_p:\n1: call 2f\ntest %eax, %eax\njne 1b\nret\n\
                 _f:\n2: mov 0x14(%esi), %ecx\nxor %eax, %eax\ntest %ecx, %ecx\nje 3f\n\
                 cmpl $0, 0x18(%esi)\njl 3f\nmov $1, %eax\n3: ret",
            ),
        ] {
            assert!(polls(src, m32), "m32 {m32}:\n{src}");
        }
    }

    /// Each loop does one thing a wait does not. With that replaced it is a poll loop, so nothing
    /// else in it is what the detector refuses.
    #[test]
    fn loops_that_make_progress_are_not_poll_loops() {
        for (what, m32, src, own, instead) in [
            (
                "counts its passes in memory",
                false,
                "_p:\n1: addq $1, 0x30(%r12)\ncmpb $0, (%r12)\nje 1b",
                "addq $1, 0x30(%r12)\n",
                "",
            ),
            (
                "stores what it read",
                true,
                "_p:\n1: mov (%ebx), %eax\nmov %eax, 0x10(%ebp)\ntest %eax, %eax\nje 1b",
                "mov %eax, 0x10(%ebp)\n",
                "",
            ),
            (
                "gives up after a number of passes",
                false,
                "_p:\n1: cmpl $0, (%r13)\njne 2f\ndec %r9d\njne 1b\n2: ret",
                "dec %r9d\n",
                "",
            ),
            (
                "gives up after a number of passes",
                true,
                "_p:\n1: mov (%esi), %eax\ntest %eax, %eax\njne 2f\nsub $1, %edi\njne 1b\n2: ret",
                "sub $1, %edi\n",
                "",
            ),
            (
                "takes a lock bit",
                false,
                "_p:\n1: lock btsl $3, (%rbp)\njc 1b",
                "lock btsl",
                "btl",
            ),
            (
                "takes a lock by exchange",
                true,
                "_p:\n1: mov $1, %eax\nxchg %eax, (%ecx)\ntest %eax, %eax\njne 1b",
                "xchg %eax, (%ecx)",
                "mov (%ecx), %eax",
            ),
            (
                "calls a function that counts its calls",
                false,
                "_p:\n1: call 2f\ntest %eax, %eax\nje 1b\nret\n\
                 _f:\n2: incl 0x24(%rsi)\nmov (%rsi), %eax\nret",
                "incl 0x24(%rsi)\n",
                "",
            ),
            (
                "calls a function that stores its answer",
                true,
                "_p:\n1: call 2f\ntest %eax, %eax\nje 1b\nret\n\
                 _f:\n2: mov (%esi), %eax\nmov %eax, 8(%esi)\nret",
                "mov %eax, 8(%esi)\n",
                "",
            ),
            (
                "searches bytes for a comma",
                false,
                "_p:\n1: cmpb $0x2c, (%rdi)\nlea 1(%rdi), %rdi\njne 1b",
                "lea 1(%rdi), %rdi\n",
                "",
            ),
            (
                "searches words for a value",
                true,
                "_p:\n1: cmp %eax, (%edx)\nlea 4(%edx), %edx\njne 1b",
                "lea 4(%edx), %edx\n",
                "",
            ),
        ] {
            assert!(!polls(src, m32), "{what} (m32 {m32}):\n{src}");
            let wait = src.replace(own, instead);
            assert_ne!(wait, src);
            assert!(polls(&wait, m32), "m32 {m32}:\n{wait}");
        }
    }

    /// Two short loops, one inside the other, and one that needs a near branch; a loop before the
    /// entry, a forward branch and a second branch to a target already found add nothing. (The NOP
    /// keeps a displacement byte from reading as a branch itself, which would be listed too.)
    #[test]
    fn scan_lists_the_loops_after_the_entry() {
        let o = text(
            "_p:\n1: dec %ecx\njne 1b\n_entry:\nnop\n_outer:\n2: pause\nnop\n_inner:\n\
             3: cmpl $0, (%rsi)\nje 3b\ntest %edx, %edx\nje 3b\njs 4f\ndec %edx\njne 2b\n4: nop\n\
             _far:\n5: inc %edx\n.fill 150, 1, 0x90\ncmp %edx, %eax\njne 5b\nret",
            false,
        );
        let at = |s: &str| 0x5000 + o.sym(s) as u64;
        assert_eq!(
            scan(&o.text, 0x5000, at("entry")),
            [at("inner"), at("outer"), at("far")]
        );
        // (the translation's own entry is not listed: it is tested by itself)
        assert_eq!(scan(&o.text, 0x5000, at("outer")), [at("inner"), at("far")]);
        assert_eq!(scan(&o.text, 0x5000, at("far")), []);
    }

    /// Adds up numbers separated by commas, up to a full stop. The position is kept on the stack.
    /// The first block reads the character there and, for a '?' (not written yet), reads it
    /// again: alone, it is a wait. RDI: the sum, RDX: the number so far.
    const ADDER: &str = "_p:\n1: mov (%rsp), %rsi\nmovzbl (%rsi), %eax\ncmp $0x3f, %al\nje 1b\n\
        inc %rsi\nmov %rsi, (%rsp)\nsub $0x30, %eax\ncmp $9, %eax\nja 2f\n\
        lea (%rdx,%rdx,4), %rdx\nlea (%rax,%rdx,2), %rdx\njmp 1b\n\
        2: add %rdx, %rdi\nxor %edx, %edx\ncmp $-4, %eax\nje 1b";

    /// A text that names only the first eight registers, for i386.
    fn narrow(src: &str) -> String {
        src.replace("%r", "%e")
    }

    fn adder_key(m32: bool) -> Key {
        let src = if m32 {
            narrow(ADDER)
        } else {
            ADDER.to_string()
        };
        let o = text(&src, m32);
        poll_key(0x1000, &mut reader(&[(0x1000, &o.text)], m32)).expect("looks like a wait")
    }

    #[test]
    fn the_adders_key_holds_its_position() {
        for m32 in [false, true] {
            let k = adder_key(m32);
            // (its first block writes RAX and RSI only)
            assert_eq!(k.keep, 0xffff & !(1 << 0 | 1 << 6), "m32 {m32}");
            let m = k.loads[0].expect("the position's load");
            assert_eq!((m.base, m.index, m.disp), (4, NO_REG, 0), "m32 {m32}");
            assert_eq!(m.size, if m32 { 4 } else { 8 });
            // (the character's address is a register the block writes)
            assert_eq!(k.loads[1..], [None; KEY_LOADS - 1]);
        }
    }

    /// 100,000 positions, 1 us apart: each begins anew. One position for as long: a delay once the
    /// threshold has passed.
    #[test]
    fn a_moving_position_is_never_delayed() {
        let key = adder_key(false);
        let p = Params::DEFAULT;
        let slot = AtomicU64::new(0);
        let mut gpr = [0u64; 16];
        gpr[4] = slot.as_ptr() as u64;
        let mut w = Wait::default();
        let mut now = 1;
        let mut enter = |position: u64| {
            slot.store(position, Relaxed);
            now += 1_000;
            let (sig, watch) = signature_watch(&gpr, false, &key);
            assert_eq!(watch, Some((gpr[4], position as u8)));
            let (next, act) = step(w, 0x1000, sig, now, p);
            w = next;
            act
        };
        for n in 0..100_000 {
            assert_eq!(enter(0x7000_0000 + n), Act::Begin, "position {n}");
        }
        let still = 0x7000_0000 + 99_999;
        let threshold = p.spin_ns / 1_000;
        for n in 1..threshold {
            assert_eq!(enter(still), Act::Spin, "pass {n}");
        }
        assert_eq!(enter(still), Act::Back);
        assert_eq!(enter(still + 1), Act::Begin);
    }

    /// A wait's value and watched address: from the loads that can be read, and without a fault
    /// where one cannot.
    #[test]
    fn unreadable_loads_have_a_stable_value() {
        let o = text(
            "_p:\n1: mov (%r8), %eax\nor (%r9), %eax\ncmp %r10d, %eax\nje 1b",
            false,
        );
        let key = poll_key(0x1000, &mut reader(&[(0x1000, &o.text)], false)).expect("a wait");
        assert_eq!(key.loads.iter().flatten().count(), 2);
        let e = super::super::xcopy::tests::Edge::new();
        super::super::forget_readable(e.base, 2 * e.page as u64);
        let words = [AtomicU64::new(0x1122_3344), AtomicU64::new(0x5566_7788)];
        let [a, b] = [&words[0], &words[1]].map(|w| w.as_ptr() as u64);
        let mut gpr = [7u64; 16];

        (gpr[8], gpr[9]) = (e.edge(), b);
        let (v, watch) = signature_watch(&gpr, false, &key);
        assert_eq!(watch, Some((b, 0x88)));
        assert_eq!(signature_watch(&gpr, false, &key), (v, watch));
        // the loop's own result counts for nothing, a kept register does
        gpr[0] = 8;
        assert_eq!(signature_watch(&gpr, false, &key), (v, watch));
        gpr[10] = 8;
        assert_ne!(signature_watch(&gpr, false, &key).0, v);
        gpr[10] = 7;
        // so does what the readable load reads
        words[1].store(0x5566_7789, Relaxed);
        let (changed, watch) = signature_watch(&gpr, false, &key);
        assert_ne!(changed, v);
        assert_eq!(watch, Some((b, 0x89)));

        gpr[9] = e.edge() + 8;
        let (v, watch) = signature_watch(&gpr, false, &key);
        assert_eq!(watch, None);
        assert_eq!(signature_watch(&gpr, false, &key), (v, None));

        (gpr[8], gpr[9]) = (a, b);
        assert_eq!(signature_watch(&gpr, false, &key).1, Some((a, 0x44)));
    }

    // ---- the same loops run, with a second thread ----

    fn waiting() -> super::super::Config {
        super::super::Config {
            spinwait: true,
            ..Default::default()
        }
    }

    fn window(m32: bool) -> testkit::Window {
        if m32 {
            testkit::window32()
        } else {
            testkit::window()
        }
    }

    /// Runs `src` translated, with RBX at `data`'s start and RSP at 0x20 in it. Hold the test lock.
    fn run(src: &str, m32: bool, data: &[u8]) -> Snap {
        super::super::fault::install_guest_faults();
        let src = if m32 { narrow(src) } else { src.to_string() };
        let o = text(&src, m32);
        let w = window(m32);
        let mut snap = Snap {
            rflags: 0x202,
            mxcsr: 0x1f80,
            ..Snap::default()
        };
        snap.gpr[3] = w.data;
        snap.gpr[4] = w.data + 0x20;
        let case = Case {
            name: "spinwait",
            code: o.func("p"),
            data,
            snap,
            flag_mask: 0,
        };
        let run = if m32 {
            testkit::run_emulated32
        } else {
            testkit::run_emulated
        };
        run(&case, crate::Mode::Jit, waiting()).expect("runs").0
    }

    /// Calls `then` on another thread once the guest has set the byte at `started` and a wait has
    /// backed off (or five seconds have passed), while `guest` runs.
    fn beside<T>(started: u64, then: impl FnOnce() + Send, guest: impl FnOnce() -> T) -> T {
        // SAFETY: a byte of the data window, mapped for the life of the process and written by the
        // guest meanwhile; the test lock is held.
        let started = unsafe { AtomicU8::from_ptr(started as *mut u8) };
        started.store(0, Relaxed);
        std::thread::scope(|s| {
            s.spawn(move || {
                let (n, end) = (
                    SPIN_BACKOFFS.load(Relaxed),
                    Instant::now() + Duration::from_secs(5),
                );
                while (started.load(Relaxed) == 0 || SPIN_BACKOFFS.load(Relaxed) == n)
                    && Instant::now() < end
                {
                    std::thread::sleep(Duration::from_micros(200));
                }
                then();
            });
            guest()
        })
    }

    #[test]
    fn a_wait_ends_when_another_thread_sets_the_flag() {
        let _g = testkit::lock();
        // the flag at 8, a number at 0x10 that is valid once the flag is set, tripled
        let flag = "_p:\nmovb $1, (%rbx)\n1: mov 8(%rbx), %ecx\ntest %ecx, %ecx\nje 1b\n\
                    mov 0x10(%rbx), %eax\nlea (%rax,%rax,2), %rax";
        let answer = "_p:\nmovb $1, (%rbx)\n1: call 2f\ntest %eax, %eax\nje 1b\n\
                      mov 0x10(%rbx), %eax\nlea (%rax,%rax,2), %rax\njmp 3f\n\
                      2: mov 8(%rbx), %eax\nand $1, %eax\nret\n3: nop";
        for m32 in [false, true] {
            if m32 && testkit::skip_i386() {
                continue;
            }
            for src in [flag, answer] {
                let data = window(m32).data;
                let before = (SPIN_LOOPS.load(Relaxed), SPIN_BACKOFFS.load(Relaxed));
                let s = beside(
                    data,
                    move || {
                        // SAFETY: aligned words of the data window, as in `beside`.
                        let word = |o: u64| unsafe { AtomicU64::from_ptr((data + o) as *mut u64) };
                        word(0x10).store(14, Relaxed);
                        word(8).store(1, Release);
                    },
                    || run(src, m32, &[0; 0x40]),
                );
                assert_eq!(s.gpr[0], 42, "m32 {m32}");
                assert!(SPIN_LOOPS.load(Relaxed) > before.0, "m32 {m32}: not found");
                assert!(
                    SPIN_BACKOFFS.load(Relaxed) > before.1,
                    "m32 {m32}: never backed off"
                );
            }
        }
    }

    /// The adder over 100,000 characters: no delay. With a character that is not there yet it
    /// waits, and ends with the right sum once another thread has written it.
    #[test]
    fn the_adder_is_delayed_only_while_it_waits() {
        let _g = testkit::lock();
        let mut list = String::new();
        let mut sum = 0;
        while list.len() < 100_000 {
            let n = list.len() as u64 * 7 % 1000;
            list += &format!("{n},");
            sum += n;
        }
        list.pop();
        list.push('.');
        for m32 in [false, true] {
            if m32 && testkit::skip_i386() {
                continue;
            }
            let at = window(m32).data;
            let mut data = vec![0u8; 0x40];
            data[0x20..0x28].copy_from_slice(&(at + 0x40).to_le_bytes());
            data.extend_from_slice(list.as_bytes());

            let before = (SPIN_WAITS.load(Relaxed), SPIN_BACKOFFS.load(Relaxed));
            assert_eq!(run(ADDER, m32, &data).gpr[7], sum, "m32 {m32}");
            assert!(
                SPIN_WAITS.load(Relaxed) - before.0 >= 100_000,
                "m32 {m32}: every position is seen"
            );
            assert_eq!(SPIN_BACKOFFS.load(Relaxed), before.1, "m32 {m32}: delayed");

            let hole = 0x40 + list.len() / 2;
            let there = std::mem::replace(&mut data[hole], b'?');
            let src = ADDER.replacen("_p:\n", "_p:\nmovb $1, (%rbx)\n", 1);
            let s = beside(
                at,
                move || {
                    // SAFETY: a byte of the data window, as in `beside`.
                    unsafe { AtomicU8::from_ptr((at + hole as u64) as *mut u8) }
                        .store(there, Release);
                },
                || run(&src, m32, &data),
            );
            assert_eq!(s.gpr[7], sum, "m32 {m32}");
            assert!(
                SPIN_BACKOFFS.load(Relaxed) > before.1,
                "m32 {m32}: never waited"
            );
        }
    }

    #[test]
    fn plain_spins_are_poll_loops() {
        // cmp dword [0x2000], 0; jne
        assert!(is_poll(
            &[(0x1000, &[0x83, 0x3d, 0, 0x20, 0, 0, 0, 0x75, 0xf7])],
            true
        ));
        // pause; mov eax, [ecx]; test eax, eax; jne (both modes)
        let p: &[u8] = &[0xf3, 0x90, 0x8b, 0x01, 0x85, 0xc0, 0x75, 0xf8];
        assert!(is_poll(&[(0x1000, p)], true));
        assert!(is_poll(&[(0x1000, p)], false));
        // call a getter: mov eax, [ecx]; ret
        let c: &[u8] = &[0xe8, 0xfb, 0, 0, 0, 0x85, 0xc0, 0x75, 0xf7];
        assert!(is_poll(&[(0x1000, c), (0x1100, &[0x8b, 0x01, 0xc3])], true));
    }

    #[test]
    fn loops_that_move_or_write_are_not() {
        // strlen: mov al, [esi]; inc esi; test al, al; jnz
        assert!(!is_poll(
            &[(0x1000, &[0x8a, 0x06, 0x46, 0x84, 0xc0, 0x75, 0xf9])],
            true
        ));
        // a bounded spin: pause; dec esi; jz out; cmp dword [ecx], 0; jne
        let b: &[u8] = &[0xf3, 0x90, 0x4e, 0x74, 0x07, 0x83, 0x39, 0x00, 0x75, 0xf6];
        assert!(!is_poll(&[(0x1000, b)], true));
        // a deadline: cmp dword [0x7ffe0320], 5 (KUSER TickCountLow); jb
        let d: &[u8] = &[0x83, 0x3d, 0x20, 0x03, 0xfe, 0x7f, 0x05, 0x72, 0xf7];
        assert!(!is_poll(&[(0x1000, d)], true));
        // (64-bit: the absolute form takes a SIB byte; modrm 0x3d alone is RIP-relative)
        let d64: &[u8] = &[0x83, 0x3c, 0x25, 0x20, 0x03, 0xfe, 0x7f, 0x05, 0x72, 0xf6];
        assert!(!is_poll(&[(0x1000, d64)], false));
        // a store: mov dword [ecx], 1; cmp dword [ecx], 0; jne
        let s: &[u8] = &[0xc7, 0x01, 1, 0, 0, 0, 0x83, 0x39, 0x00, 0x75, 0xf5];
        assert!(!is_poll(&[(0x1000, s)], true));
        // a callee that stores, or calls
        let c: &[u8] = &[0xe8, 0xfb, 0, 0, 0, 0x85, 0xc0, 0x75, 0xf7];
        assert!(!is_poll(
            &[(0x1000, c), (0x1100, &[0x89, 0x01, 0xc3])],
            true
        ));
        assert!(!is_poll(
            &[(0x1000, c), (0x1100, &[0xe8, 0, 0, 0, 0, 0xc3])],
            true
        ));
        // a stdcall callee (RET 4) leaves the stack moved
        assert!(!is_poll(
            &[(0x1000, c), (0x1100, &[0x8b, 0x01, 0xc2, 4, 0])],
            true
        ));
        // no memory read: an endless register loop
        assert!(!is_poll(&[(0x1000, &[0x85, 0xc0, 0x75, 0xfc])], true));
        // a locked read-modify-write
        let l: &[u8] = &[0xf0, 0x0f, 0xb1, 0x11, 0x75, 0xfa];
        assert!(!is_poll(&[(0x1000, l)], true));
        // a branch into the body: cmp [ecx], 0; je +3; cmp [edx], 0; jne
        let j: &[u8] = &[0x83, 0x39, 0x00, 0x74, 0x03, 0x83, 0x3a, 0x00, 0x75, 0xf6];
        assert!(!is_poll(&[(0x1000, j)], true));
        // a pointer chase: mov ecx, [ecx]; test ecx, ecx; jnz
        assert!(!is_poll(
            &[(0x1000, &[0x8b, 0x09, 0x85, 0xc9, 0x75, 0xfa])],
            true
        ));
        // the stack pointer moves: pop eax; cmp eax, 0; jne
        assert!(!is_poll(
            &[(0x1000, &[0x58, 0x83, 0xf8, 0x00, 0x75, 0xfa])],
            true
        ));
    }

    /// MP107-REG: the scan's copy stops at the end of the readable code (each page after the
    /// first probed before the copy reaches it) and takes the whole [`SCAN_BYTES`] inside it.
    #[test]
    fn guest_bytes_stop_before_an_unreadable_page() {
        let e = super::super::xcopy::tests::Edge::new();
        super::super::forget_readable(e.base, 2 * e.page as u64);
        for back in [1u64, 8, 0x1c7, 0x200, 0x1000, 0x1001] {
            let a = e.edge() - back;
            let b = guest_bytes(a);
            assert_eq!(
                b.len() as u64,
                back.min(SCAN_BYTES as u64),
                "back {back:#x}"
            );
            assert!(
                b.iter()
                    .enumerate()
                    .all(|(k, &x)| x == (a - e.base + k as u64) as u8)
            );
        }
        let mid = e.base + ((e.page as u64 / 2) & !0xfff) - 0x39;
        assert_eq!(guest_bytes(mid).len(), SCAN_BYTES);
    }

    #[test]
    fn a_wait_spins_then_backs_off() {
        let p = Params {
            spin_ns: 50_000,
            sleep_us: 20,
        };
        let (w, a) = step(Wait::default(), 0x10, 7, 1_000, p);
        assert_eq!((a, w.first), (Act::Begin, 1_000));
        let (w, a) = step(w, 0x10, 7, 40_000, p);
        assert_eq!(a, Act::Spin);
        let (w, a) = step(w, 0x10, 7, 51_000, p);
        assert_eq!(a, Act::Back);
        // still the same wait after a sleep
        let (w2, a) = step(w, 0x10, 7, 90_000, p);
        assert_eq!((a, w2.first), (Act::Back, 1_000));
        // another loop, or a long pause, begins another wait
        assert_eq!(step(w, 0x20, 7, 52_000, p).1, Act::Begin);
        assert_eq!(step(w, 0x10, 7, 51_000 + 600_000, p).1, Act::Begin);
        // a wait that backed off VALVE_NS spins from then on, until it ends
        let mut w = w2;
        let mut t = 90_000;
        while t < 1_000 + 50_000 + VALVE_NS {
            let (n, a) = step(w, 0x10, 7, t, p);
            assert_eq!(a, Act::Back, "at {t}");
            w = n;
            t += 100_000;
        }
        let (w, a) = step(w, 0x10, 7, t, p);
        assert_eq!((a, w.valved), (Act::Valve, true));
        let (w, a) = step(w, 0x10, 7, t + 100_000, p);
        assert_eq!(a, Act::Spin);
        assert_eq!(step(w, 0x20, 7, t + 200_000, p).1, Act::Begin);
    }

    /// VMMATE_SPIN_PARK: on unless 0, off or yield.
    #[test]
    fn spin_park_switch() {
        assert!(spin_park_from(None));
        assert!(spin_park_from(Some("1")));
        assert!(spin_park_from(Some("spin")));
        for v in ["0", "off", "OFF", " 0", "yield"] {
            assert!(!spin_park_from(Some(v)), "{v}");
        }
    }

    /// SPIN-PARK paces only where WFE is bounded by an event stream (macOS on Apple silicon).
    #[test]
    fn valved_waits_never_pace() {
        let w = Wait {
            first: 0,
            ..Wait::default()
        };
        assert!(!paces(&w, PACE_NS - 1));
        assert!(paces(&w, PACE_NS));
        let w = Wait { valved: true, ..w };
        assert!(!paces(&w, VALVE_NS * 2));
    }

    #[test]
    fn pacing_needs_an_event_stream() {
        assert_eq!(
            pace_ok(now_ns()),
            cfg!(all(target_arch = "aarch64", target_os = "macos"))
        );
    }

    /// SPIN-PARK's back-off sleeps at least what it asks for on the thread's kqueue timer.
    #[cfg(target_os = "macos")]
    #[test]
    fn back_offs_sleep_on_the_threads_timer() {
        use std::time::{Duration, Instant};
        let t = Instant::now();
        for _ in 0..20 {
            assert!(kq_sleep(50));
        }
        let e = t.elapsed();
        assert!(
            e >= Duration::from_micros(1_000) && e < Duration::from_secs(2),
            "{e:?}"
        );
    }

    /// Row 124 L2: a head whose key is not recorded (the map cleared) gets it from its code, and a
    /// key recorded again (code replaced) reaches threads that cached the old one.
    #[test]
    fn keys_are_found_again_and_replaced() {
        // pause; mov eax, [rcx]; test eax, eax; jne
        let mut code = vec![0xf3u8, 0x90, 0x8b, 0x01, 0x85, 0xc0, 0x75, 0xf8];
        code.extend_from_slice(&[0xcc; 16]);
        let head = code.as_ptr() as u64;
        set_key(head, None);
        let k = key_of(head, false);
        assert_eq!(Some(k), poll_key(head, &mut |x| guest_inst(x, false)));
        assert!(k.loads[0].is_some());
        let other = Key {
            keep: 1,
            loads: [None; KEY_LOADS],
        };
        set_key(head, Some(other));
        assert_eq!(key_of(head, false), other);
        set_key(head, None);
    }

    /// Row 128 G2: a key the helper finds again never replaces the translator's.
    #[test]
    fn the_translators_key_wins() {
        let head = 0x7ffe_5000_1000;
        let mine = Key {
            keep: 3,
            loads: [None; KEY_LOADS],
        };
        set_key(head, Some(mine));
        let found = Key::default();
        assert_eq!(add_key(head, found), mine);
        set_key(head, None);
        assert_eq!(add_key(head, found), found);
        set_key(head, None);
    }

    /// Row 128 G1: once the translator stops changing a head's key, every thread reads the last
    /// one, however its reads interleaved with the changes.
    #[test]
    fn a_reader_ends_with_the_last_key() {
        let head = 0x7ffe_5000_2000;
        let key = |n: u32| Key {
            keep: n,
            loads: [None; KEY_LOADS],
        };
        set_key(head, Some(key(1)));
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let s = stop.clone();
        let reader = std::thread::spawn(move || {
            while !s.load(std::sync::atomic::Ordering::Acquire) {
                key_of(head, false);
            }
            key_of(head, false)
        });
        for n in 0..20_000u32 {
            set_key(head, Some(key(n % 7 + 1)));
        }
        set_key(head, Some(key(99)));
        stop.store(true, std::sync::atomic::Ordering::Release);
        assert_eq!(reader.join().unwrap(), key(99));
        set_key(head, None);
    }

    /// Row 124 L1: a loop whose wait reached the valve is latched for good.
    #[test]
    fn valved_loops_are_latched() {
        assert!(!latched(0x7fff_1234));
        latch(0x7fff_1234);
        assert!(latched(0x7fff_1234));
        assert!(!latched(0x7fff_1238));
    }

    /// Every poll loop the detector finds in a PE image's code sections, for review
    /// (`SPINWAIT_SCAN_DLL=<path> cargo test -p vmmate-x86 --lib -- --ignored scan_a_pe_image`).
    #[test]
    #[ignore]
    fn scan_a_pe_image() {
        let Ok(path) = std::env::var("SPINWAIT_SCAN_DLL") else {
            return;
        };
        let b = std::fs::read(&path).expect("image");
        let u16_at = |o: usize| u16::from_le_bytes([b[o], b[o + 1]]) as usize;
        let u32_at = |o: usize| u32::from_le_bytes(b[o..o + 4].try_into().unwrap()) as usize;
        let pe = u32_at(0x3c);
        let opt = pe + 24;
        let m32 = u16_at(opt) == 0x10b;
        let base = if m32 {
            u32_at(opt + 28) as u64
        } else {
            u64::from_le_bytes(b[opt + 24..opt + 32].try_into().unwrap())
        };
        let secs: Vec<(usize, usize, usize, usize, usize)> = (0..u16_at(pe + 6))
            .map(|i| {
                let s = opt + u16_at(pe + 20) + 40 * i;
                (
                    u32_at(s + 12),
                    u32_at(s + 8),
                    u32_at(s + 20),
                    u32_at(s + 16),
                    u32_at(s + 36),
                )
            })
            .collect();
        let len = secs.iter().map(|s| s.0 + s.1.max(s.3)).max().unwrap_or(0);
        let mut img = vec![0u8; len];
        for &(va, _, raw, rsz, _) in &secs {
            let n = rsz.min(b.len().saturating_sub(raw));
            img[va..va + n].copy_from_slice(&b[raw..raw + n]);
        }
        let mut read = |a: u64| {
            let r = a.checked_sub(base)? as usize;
            (r < img.len()).then_some(())?;
            decode_mode(&img[r..(r + 16).min(img.len())], a, m32).ok()
        };
        let mut n = 0;
        for &(va, vs, _, _, ch) in &secs {
            if ch & 0x2000_0000 == 0 {
                continue;
            }
            let code = img[va..va + vs].to_vec();
            for t in scan(&code, base + va as u64, 0) {
                if poll_loop(t, &mut read) {
                    n += 1;
                    println!("poll loop at {t:#x} (rva {:#x})", t - base);
                }
            }
        }
        println!("{path}: {n} poll loops (image base {base:#x}, 32-bit {m32})");
    }

    #[test]
    fn params_parse() {
        assert_eq!(params_from(None, None), Params::DEFAULT);
        assert_eq!(
            params_from(Some("200"), Some("0")),
            Params {
                spin_ns: 200_000,
                sleep_us: 0
            }
        );
        assert_eq!(params_from(Some("x"), Some("99999")).sleep_us, 10_000);
    }
}

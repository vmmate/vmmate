//! Function-seeded tier 2 (HOT-TIER stage B, docs/designs/x86-t2-func.md, whose §8
//! is binding): the trigger. With Config::tier2_func, a tier-1 block translated as a direct
//! CALL's target (Jit::link of a BL slot), at a known function entry (jit/funcseed.rs) or at a
//! head counted before (a unit's entry among them, never a unit's interior, an ARM64EC entry or
//! a native binding: Jit::t2_head's checks) starts, after its two-word safe point, with
//!
//! ```text
//!   nop                          ; patched to `b past` once the head is decided
//!   add  x16, x23, #0x401, lsl #12
//!   ldr  w17, [x16, #4 * slot]
//!   sub  w17, w17, #1
//!   str  w17, [x16, #4 * slot]
//!   tbnz w17, #31, ask           ; ask: rip = head, EXIT_FAULT code T2F_ASK
//! past:
//! ```
//!
//! on the head's counter in the data area (data::T2F; no load, no flags written). The
//! translator emits slot 0 with a HostRel::T2Count relocation; Jit::publish resolves it for
//! this process (Jit::t2f_resolve), for fresh, staged and cache-loaded blocks alike, or patches
//! the NOP into `b past` when the head gets no slot. Only B and NOP are swapped under running
//! threads (tier2/mod.rs t2_dropped's note); the counter's other words never change once
//! published.
//!
//! The run loop takes an ask to Jit::t2_func_wants, which either re-arms the counter
//! (another thread holds the head, the translations changed since the code was entered), or
//! patches the countdown out for good (the head is installed, refused or given up), or hands
//! the head to the function profile.
//!
//! Call-outs (§8.5, Config::t2func_callout): a CALL the profile does not follow (past
//! MAX_DEPTH_F, or into a callee whose first step stops it: an exit, a native binding, a
//! system call) is made by the profile itself, which then pushes the thread's return-ring entry
//! (the return address, the resume stub: Jit::t2f_stub) and suspends the invocation in
//! JitThread::t2f_susp while tier 1 runs the callee. Its return to that address resumes the
//! profile: through the stub (a ring hit, T2F_RESUME), or the run loop arriving there (a native
//! boundary's return, a ring miss that missed the table too), with RSP between the CALL's and
//! the invocation's own entry value. A ring miss that hits the table runs tier 1 at the return
//! address and leaves the invocation suspended. A stub hit at the return address with RSP out of
//! range, the run loop above the invocation's entry RSP, or an invocation suspended longer than
//! F_WALL abandons it; the profile kept so far goes back to T2::fprof.

use super::super::translate::HostRel;
use super::super::{EXIT_FAULT, FOP, FS2, Jit, JitThread, T2F_RESUME, Tso, a64, cache, data};
use super::{
    F_ABANDONED, F_ASKS, F_CALLOUTS, F_NO_SLOT, F_PATCHED, F_REARMS, F_RESUMES, F_SLOTS,
    PRE_REFUSED, PRE_REFUSED_X87, PROFILE_BUDGET, PROFILE_NS, PROFILE_STEPS, Profile, REFUSED,
    T1_HEAD, give_up, is_x87_op, log, lower, note_window_text, window_step,
};
use crate::Exit;
use crate::decode::{self, Op};
use crate::interp::Fault;
use crate::state::CpuState;
use crate::state::reg;
use std::sync::atomic::{AtomicI32, Ordering::Relaxed};

/// The countdown's words after the NOP (the relocation's offset is the NOP's).
pub(crate) const ADD_X16: u32 = 0x9140_0000 | (data::T2F >> 12) << 10 | 23 << 5 | 16;
const _: () = assert!(data::T2F & 0xfff == 0 && data::T2F >> 12 <= 0xfff);
const LDR_W17: u32 = 0xB940_0000 | 16 << 5 | 17;
const SUB_W17: u32 = 0x5100_0400 | 17 << 5 | 17;
const STR_W17: u32 = 0xB900_0000 | 16 << 5 | 17;
/// Bytes from the NOP to the word after the countdown (`b past`).
const PAST: usize = 24;
/// Byte offset of the NOP in a block (after the safe point's LDRB and CBNZ).
pub(crate) const AT: usize = 8;
/// Calls a counter is re-armed with after a transient refusal (§8.3).
const REARM: i32 = 256;

/// Emit the countdown (its slot 0, resolved at publish): the TBNZ's position, which the
/// translator points at its ask stub.
pub(crate) fn emit(a: &mut a64::Asm) -> usize {
    for w in [a64::NOP, ADD_X16, LDR_W17, SUB_W17, STR_W17] {
        a.e(w);
    }
    a.tbz_fwd(true, 17, 31)
}

/// A counter's LDR or STR on slot `s` (byte offset 4 * s: the scaled imm12).
fn with_slot(w: u32, s: u32) -> u32 {
    (w & !(0xfff << 10)) | s << 10
}

impl Jit {
    /// The translation of `rip` being made gets a counter (`unit`: it is a unit, whose entry
    /// may count; a block inside a unit may not).
    pub(crate) fn t2f_counts(&self, rip: u64, unit: bool) -> bool {
        self.cfg.t2f_on()
            && (self.t2f_call
                || self.t2.fslots.contains_key(&rip)
                || super::super::funcseed::function_at(self, rip).is_some_and(|f| f.entry == rip))
            && !self.t2.tried.contains(&rip)
            && (unit || !self.in_unit(rip))
            && self.t2_head(rip)
    }

    /// Counter slot `s` of the data area's table.
    fn t2f_counter(&self, s: u32) -> &AtomicI32 {
        debug_assert!(s < data::T2F_SLOTS);
        // SAFETY: inside our data area (data::SIZE covers T2F_SLOTS counters), 4-byte aligned;
        // generated code reads and writes it with plain 32-bit loads and stores, which a
        // relaxed atomic access of the same size and place does not tear.
        unsafe { AtomicI32::from_ptr(self.data.add((data::T2F + 4 * s) as usize).cast()) }
    }

    /// The counter slot of `head` (a new one armed with Config::t2func_hot), None when it
    /// gets none: tier 2's function seeds off, the head tried or not one tier 2 takes, or the
    /// slots used up until the next flush.
    pub(super) fn t2f_slot(&mut self, head: u64) -> Option<u32> {
        if !self.cfg.t2f_on() || self.t2.tried.contains(&head) {
            return None;
        }
        if let Some(&s) = self.t2.fslots.get(&head) {
            return Some(s);
        }
        if self.t2.fslots.len() >= data::T2F_SLOTS as usize {
            F_NO_SLOT.fetch_add(1, Relaxed);
            return None;
        }
        if !self.t2_head(head) {
            return None;
        }
        let s = self.t2.fslots.len() as u32;
        self.t2.fslots.insert(head, s);
        self.t2f_counter(s)
            .store(self.cfg.t2func_hot.min(i32::MAX as u32) as i32, Relaxed);
        F_SLOTS.fetch_add(1, Relaxed);
        Some(s)
    }

    /// Jit::publish: each counter of `code` (HostRel::T2Count) on this process's slot for its
    /// head, or patched out.
    pub(in crate::jit) fn t2f_resolve(&mut self, code: &mut [u32], hrelocs: &[(u32, HostRel)]) {
        for &(off, r) in hrelocs {
            let HostRel::T2Count(head) = r else {
                continue;
            };
            let k = off as usize / 4;
            if k + 5 >= code.len() || code[k + 1] != ADD_X16 || off as usize != AT {
                debug_assert!(false, "no counter at {off:#x}");
                continue;
            }
            // (a block whose own back edge enters it at its start would count every iteration
            // as a call: no counter, its loop is tier 2's loop head)
            let looping = super::super::cache::back_target(code) == Some(0);
            match self.t2f_slot(head).filter(|_| !looping) {
                Some(s) => {
                    code[k] = a64::NOP;
                    code[k + 2] = with_slot(code[k + 2], s);
                    code[k + 4] = with_slot(code[k + 4], s);
                }
                None => code[k] = a64::b_word(0, PAST),
            }
        }
    }

    /// Run `head`'s counter down no more: its blocks' countdowns become `b past` (the head's
    /// translation and its kept tier-1 block under T1_HEAD), and the counter goes to i32::MAX
    /// for any other copy still counting.
    pub(super) fn t2f_patch_out(&mut self, head: u64) {
        if let Some(&s) = self.t2.fslots.get(&head) {
            self.t2f_counter(s).store(i32::MAX, Relaxed);
        }
        let _w = cache::WriteWindow::open();
        for key in [head, T1_HEAD | head] {
            let Some(p) = self
                .blocks
                .get(&key)
                .filter(|b| b.host_len >= AT + PAST)
                .map(|b| b.host + AT)
            else {
                continue;
            };
            // SAFETY: two words inside the block's code (host_len checked).
            let (w0, w1) = unsafe { (*(p as *const u32), *((p + 4) as *const u32)) };
            if w0 != a64::NOP || w1 != ADD_X16 {
                continue;
            }
            if let Some(c) = self.cache_at(p) {
                c.write(p, &[a64::b_word(p, p + PAST)]);
                F_PATCHED.fetch_add(1, Relaxed);
            }
        }
    }

    /// `head`'s region was dropped and it may tier up again: its counter (patched out at
    /// install) counts from Config::t2func_hot again in the translations made from now on.
    pub(super) fn t2f_requeue(&self, head: u64) {
        if let Some(&s) = self.t2.fslots.get(&head) {
            self.t2f_counter(s)
                .store(self.cfg.t2func_hot.min(i32::MAX as u32) as i32, Relaxed);
        }
    }

    fn t2f_rearm(&self, head: u64) {
        if let Some(&s) = self.t2.fslots.get(&head) {
            self.t2f_counter(s).store(REARM, Relaxed);
            F_REARMS.fetch_add(1, Relaxed);
        }
    }

    /// A counter of `head` ran out in code entered at `epoch` (T2F_ASK): Some, the run loop
    /// profiles one more invocation into the head's profile, taken out of T2 meanwhile (§8.3);
    /// None, the counter was re-armed or patched out. t2_wants' gates.
    pub(super) fn t2_func_wants(&mut self, head: u64, epoch: u64) -> Option<Want> {
        F_ASKS.fetch_add(1, Relaxed);
        if !self.t2.fslots.contains_key(&head) {
            // (code of a flushed cache, or a counter whose slot was never this head's: patched
            // out, so no block keeps asking)
            self.t2f_patch_out(head);
            return None;
        }
        if epoch != self.epoch || self.t2_in_flight(head) {
            self.t2f_rearm(head);
            return None;
        }
        if !self.cfg.t2f_on()
            || self.cfg.single_step
            || !matches!(self.cfg.tso, Tso::None | Tso::Hardware)
            || self.smc_id.is_none()
            || !super::super::fault::guest_faults_on()
            || self.t2.tried.contains(&head)
        {
            self.t2f_patch_out(head);
            return None;
        }
        if (self.cfg.given_up_checks && super::super::smc::given_up(head))
            || self.t2_stops_at(head)
            || !self.t2_budget_ok()
        {
            self.t2.tried.insert(head);
            self.t2f_patch_out(head);
            return None;
        }
        if let Err(op) = self.t2_head_lowered(head) {
            REFUSED.fetch_add(1, Relaxed);
            PRE_REFUSED.fetch_add(1, Relaxed);
            if op.is_some_and(is_x87_op) {
                PRE_REFUSED_X87.fetch_add(1, Relaxed);
            }
            log(format!(
                "function {head:#x}: refused before profiling: {op:?}"
            ));
            self.t2.tried.insert(head);
            self.t2f_patch_out(head);
            return None;
        }
        // (a profile from code entered at another epoch: its instructions are used only if
        // their bytes are still the ones decoded, else it starts over)
        let kept = self
            .t2
            .fprof
            .remove(&head)
            .filter(|f| f.epoch == self.epoch || f.p.nodes.iter().all(super::PNode::current));
        if kept.is_none() && self.t2.fprof.len() >= MAX_FPROF {
            self.t2f_rearm(head);
            return None;
        }
        let mut prof = kept.unwrap_or_else(|| FProf {
            p: Profile {
                func: true,
                ..Profile::new(head)
            },
            t0: std::time::Instant::now(),
            epoch,
            abandons: 0,
        });
        prof.epoch = self.epoch;
        self.t2.inflight.insert(head, epoch);
        let callout = self.cfg.t2f_callout_on() && self.t2f_stub() != 0;
        Some(Want {
            head,
            epoch,
            prof,
            callout,
        })
    }

    /// The resume stub of call-outs (made once per cache unit, in the current one):
    /// `movz x17, T2F_RESUME << 2 | EXIT_FAULT; b exit`. A ring entry's host is entered by a
    /// return that compared the entry's guest address with the one it popped into x16, so the
    /// exit's rip is the return address. (NZCV-CARRIER: the return brings the flags in the
    /// carrier, so its record form first, as tier 1's exits into Rust.) 0: no room in the cache, or the exit stub beyond a
    /// branch's reach. Taken under the lock right before each push (a unit that is retired
    /// afterwards bumps the epoch, and the thread resets its ring before it runs code again).
    fn t2f_stub(&mut self) -> usize {
        if self.t2.rstub != 0 && self.cache.holds(self.t2.rstub) {
            return self.t2.rstub;
        }
        let at = self.cache.cursor();
        let mut words = Vec::with_capacity(4);
        if self.cfg.carrier_on() {
            words.push(0xD53B_4200 | FS2);
            words.push(0xD280_0000 | (crate::flags::NZCV_OP as u32) << 5 | FOP);
        }
        let b = at + 4 * (words.len() + 1);
        if self.cache.remaining() < 64 << 10 || !a64::b_reaches(b, self.stubs.exit) {
            return 0;
        }
        let code = (T2F_RESUME << 2 | EXIT_FAULT) as u32;
        words.push(0xD280_0000 | code << 5 | 17);
        words.push(a64::b_word(b, self.stubs.exit));
        let _w = cache::WriteWindow::open();
        let host = self.cache.push(&words);
        debug_assert_eq!(host, at);
        self.t2.rstub = host;
        host
    }

    /// The head of a function profile is decided (installed, refused or given up): never
    /// counted or asked for again until a flush.
    fn t2f_done(&mut self, head: u64) {
        self.t2.tried.insert(head);
        self.t2.fprof.remove(&head);
        self.t2f_patch_out(head);
    }
}

/// A function head's profile between invocations (in T2::fprof while no thread adds to it).
pub(super) struct FProf {
    p: Profile,
    /// When its first invocation was asked for.
    t0: std::time::Instant,
    /// The translation epoch its last invocation started at.
    epoch: u64,
    /// Invocations abandoned at a call-out (MAX_ABANDONS: the head is given up).
    abandons: u8,
}

/// Abandoned invocations after which a function head is given up.
const MAX_ABANDONS: u8 = 4;

/// Where a call-out's invocation goes on: the CALL's node, its return address, RSP before the
/// CALL, RSP at the invocation's start and the steps it ran.
pub(super) struct Resume {
    node: u32,
    ra: u64,
    rsp: u64,
    rsp0: u64,
    steps: u64,
}

/// An invocation suspended at a call-out (JitThread::t2f_susp): its head, the epoch of its want
/// (T2::inflight's), the epoch its translations are checked at, its profile, where it goes on,
/// whether it makes call-outs and when it was suspended.
pub(in crate::jit) struct Susp {
    head: u64,
    epoch: u64,
    code_epoch: u64,
    prof: FProf,
    at: Resume,
    callout: bool,
    t: std::time::Instant,
}

/// How a run of profile_func ended.
enum Seg {
    /// The invocation returned out of the head's frame or reached a call past MAX_DEPTH_F
    /// without call-outs; counted.
    Ended,
    /// A request pending: not an invocation.
    Pending,
    /// A call-out: the callee's first instruction is next, tier 1 runs it.
    Out(Resume),
}

/// Function profiles kept between invocations at most (a new head past it waits).
const MAX_FPROF: usize = 256;

/// What Jit::t2_func_wants hands the run loop: the head, the epoch of the code that asked and
/// the head's profile so far.
pub(super) struct Want {
    head: u64,
    epoch: u64,
    prof: FProf,
    /// Call-outs on (Config::t2f_callout_on, and a resume stub made).
    callout: bool,
}

/// Inline depth of calls a function profile follows (loop profiles: MAX_DEPTH).
const MAX_DEPTH_F: usize = 6;
/// Profile nodes a function region may have (loop regions: MAX_NODES).
const MAX_NODES_F: usize = 1024;
/// A function profile's wall time: past it the region is compiled from the invocations seen
/// (two at least), else the head is given up.
const F_WALL: std::time::Duration = std::time::Duration::from_secs(2);
impl JitThread {
    /// The run loop's side of Jit::t2_func_wants, at a counter that ran out at cpu.rip: one
    /// invocation profiled, then the profile put back (the counter re-armed) or, after
    /// Config::t2func_k invocations, compiled and installed (tier2's t2_build). With a call-out
    /// the invocation is suspended instead (Self::t2f_arrived goes on with it). One suspended
    /// invocation per thread: another head asking meanwhile waits for a later ask.
    ///
    /// # Safety
    /// Guest code at cpu.rip is mapped (JitThread::run's contract).
    pub(in crate::jit) unsafe fn t2f_ask(
        &mut self,
        cpu: &mut CpuState,
        epoch: u64,
    ) -> Option<Exit> {
        if self
            .t2f_susp
            .as_ref()
            .is_some_and(|s| s.t.elapsed() > F_WALL)
        {
            self.t2f_abandon();
        }
        let want = self.shared.lock().t2_func_wants(cpu.rip, epoch)?;
        let Want {
            head,
            epoch,
            prof,
            callout,
        } = want;
        // (a WoW64 thread in 64-bit code runs single steps: only this thread's own mode)
        if cpu.rip != head || cpu.bits32 > 1 || self.t2f_susp.is_some() {
            let mut j = self.shared.lock();
            j.t2.fprof.insert(head, prof);
            j.t2f_rearm(head);
            j.t2_landed(head, epoch);
            return None;
        }
        let s = Susp {
            head,
            epoch,
            code_epoch: epoch,
            prof,
            at: Resume {
                node: 0,
                ra: 0,
                rsp: 0,
                rsp0: 0,
                steps: 0,
            },
            callout,
            t: std::time::Instant::now(),
        };
        // SAFETY: this fn's contract.
        unsafe { self.t2f_run(cpu, s, false) }
    }

    /// The run loop at cpu.rip with an invocation suspended (`hit`: through the resume stub,
    /// [`super::super::T2F_RESUME`]): the call-out's return, with RSP between the CALL's and
    /// the invocation's entry value, goes on with its profile. A stub hit at the return address
    /// with RSP out of that range, RSP above the entry value (the frame was unwound), or an
    /// invocation suspended longer than F_WALL is abandoned. Anything else leaves it be (the
    /// callee runs on; a stub hit elsewhere is an abandoned invocation's stale ring entry). The
    /// run loop goes on at cpu.rip either way.
    ///
    /// # Safety
    /// As [`Self::t2f_ask`].
    pub(in crate::jit) unsafe fn t2f_arrived(
        &mut self,
        cpu: &mut CpuState,
        hit: bool,
    ) -> Option<Exit> {
        let s = self.t2f_susp.as_ref()?;
        let rsp = cpu.gpr[reg::RSP];
        if cpu.rip != s.at.ra || rsp < s.at.rsp || rsp > s.at.rsp0 {
            if rsp > s.at.rsp0 || (hit && cpu.rip == s.at.ra) || s.t.elapsed() > F_WALL {
                self.t2f_abandon();
            }
            return None;
        }
        // (the trap flag or a breakpoint: the interpreter would run past what they stop at)
        if cpu.flags.rflags & crate::state::fl::TF != 0 || self.dbg.active() || cpu.bits32 > 1 {
            self.t2f_abandon();
            return None;
        }
        let mut s = *self.t2f_susp.take()?;
        {
            let j = self.shared.lock();
            if j.epoch != s.code_epoch {
                // (translations dropped meanwhile: its instructions count only if their bytes
                // are still those decoded)
                if !s.prof.p.nodes.iter().all(super::PNode::current) {
                    drop(j);
                    self.t2f_susp = Some(Box::new(s));
                    self.t2f_abandon();
                    return None;
                }
                s.code_epoch = j.epoch;
            }
        }
        F_RESUMES.fetch_add(1, Relaxed);
        // SAFETY: this fn's contract.
        unsafe { self.t2f_run(cpu, s, true) }
    }

    /// The suspended invocation is dropped (counted): its profile so far goes back to T2::fprof
    /// for a later ask, unless the head has been abandoned MAX_ABANDONS times or is past F_WALL
    /// with fewer than two invocations (then given up).
    pub(in crate::jit) fn t2f_abandon(&mut self) {
        let Some(s) = self.t2f_susp.take() else {
            return;
        };
        F_ABANDONED.fetch_add(1, Relaxed);
        let Susp {
            head,
            epoch,
            mut prof,
            ..
        } = *s;
        prof.abandons = prof.abandons.saturating_add(1);
        let mut j = self.shared.lock();
        if prof.abandons >= MAX_ABANDONS || (prof.t0.elapsed() > F_WALL && prof.p.iters < 2) {
            REFUSED.fetch_add(1, Relaxed);
            log(format!(
                "function {head:#x}: given up, {} invocations abandoned at call-outs",
                prof.abandons
            ));
            j.t2f_done(head);
        } else {
            log(format!(
                "function {head:#x}: invocation abandoned at a call-out"
            ));
            j.t2.fprof.insert(head, prof);
            j.t2f_rearm(head);
        }
        j.t2_landed(head, epoch);
    }

    /// Push (key, host) on this thread's return ring at cpu.jit_ring, as tier 1's push does
    /// (translate::ring_push_words; `d2`: Config::dispatch2's layout, where a push from the
    /// bottom wraps to the top). False: the cursor is not in the ring.
    ///
    /// # Safety
    /// Called on this thread, between runs of generated code (the ring is its own).
    unsafe fn t2f_ring_push(&self, cpu: &mut CpuState, d2: bool, key: u64, host: usize) -> bool {
        let (lo, rs) = (self.ring, data::RING_SIZE);
        let c = cpu.jit_ring as usize;
        let at = if d2 {
            // (a pop of the sentinel leaves the cursor 16 bytes above the top: back to it)
            let c = c.min(lo + rs);
            if c < lo + 16 {
                if c < lo {
                    return false;
                }
                lo + rs - 16
            } else {
                c - 16
            }
        } else {
            if c < lo || c >= lo + rs {
                return false;
            }
            lo | (c.wrapping_sub(16) & (rs - 1))
        };
        // SAFETY: 16 bytes inside this thread's ring (checked above; 16-byte aligned).
        unsafe { (at as *mut [u64; 2]).write([key, host as u64]) };
        cpu.jit_ring = at as u64;
        true
    }

    /// Profile (on from s.at when `resumed`) and decide: suspended at a call-out, put back,
    /// given up, or compiled.
    ///
    /// # Safety
    /// As [`Self::t2f_ask`].
    unsafe fn t2f_run(&mut self, cpu: &mut CpuState, s: Susp, resumed: bool) -> Option<Exit> {
        let Susp {
            head,
            epoch,
            code_epoch,
            mut prof,
            at,
            callout,
            ..
        } = s;
        let t0 = std::time::Instant::now();
        let shared = &self.shared;
        // SAFETY: this fn's contract (no lock held here: is_exit takes the translation lock).
        let r = unsafe {
            profile_func(
                cpu,
                &mut prof.p,
                &shared.exit_set,
                &|a| shared.lock().t2_stops_at(a),
                callout,
                resumed.then_some(at),
            )
        };
        PROFILE_NS.fetch_add(t0.elapsed().as_nanos() as u64, Relaxed);
        if let Ok(Seg::Out(at)) = r {
            let (d2, stub) = {
                let mut j = self.shared.lock();
                (j.cfg.dispatch2, j.t2f_stub())
            };
            // (no ring entry: the callee's return reaches the run loop by a ring miss, or the
            // invocation is abandoned at F_WALL)
            if stub != 0 {
                // SAFETY: this thread's ring, outside generated code.
                let _ = unsafe { self.t2f_ring_push(cpu, d2, at.ra, stub) };
            }
            F_CALLOUTS.fetch_add(1, Relaxed);
            self.t2f_susp = Some(Box::new(Susp {
                head,
                epoch,
                code_epoch,
                prof,
                at,
                callout,
                t: std::time::Instant::now(),
            }));
            return None;
        }
        let e = self.t2f_decide(head, code_epoch, prof, r);
        self.shared.lock().t2_landed(head, epoch);
        e
    }

    /// After an invocation (profile_func's result r): the profile back with its counter
    /// re-armed, given up, or compiled at code_epoch after Config::t2func_k invocations.
    fn t2f_decide(
        &mut self,
        head: u64,
        epoch: u64,
        prof: FProf,
        r: Result<Seg, Option<Fault>>,
    ) -> Option<Exit> {
        match r {
            Ok(Seg::Ended) => {}
            Ok(_) => {
                // (a request pending: not an invocation; the next ask goes on)
                let mut j = self.shared.lock();
                j.t2.fprof.insert(head, prof);
                j.t2f_rearm(head);
                return None;
            }
            Err(f) => {
                REFUSED.fetch_add(1, Relaxed);
                log(format!("function {head:#x}: given up"));
                self.shared.lock().t2f_done(head);
                return f.map(Exit::Fault);
            }
        }
        let k = self.shared.lock().cfg.t2func_k.max(1);
        let p = &prof.p;
        let late = prof.t0.elapsed() > F_WALL;
        if p.iters < k && p.steps < u64::from(k) * PROFILE_BUDGET / 4 && !late {
            let mut j = self.shared.lock();
            j.t2.fprof.insert(head, prof);
            j.t2f_rearm(head);
            return None;
        }
        if late && p.iters < 2 {
            REFUSED.fetch_add(1, Relaxed);
            log(format!(
                "function {head:#x}: given up, {} invocation in {F_WALL:?}",
                p.iters
            ));
            self.shared.lock().t2f_done(head);
            return None;
        }
        PROFILE_STEPS.fetch_add(p.steps, Relaxed);
        // (the epoch of this invocation's code: a drop during the earlier ones refuses nothing,
        // Jit::t2_install checks every instruction's bytes)
        if self.t2_build(p, 0, epoch) {
            self.shared.lock().t2f_done(head);
            return None;
        }
        // (refused: the head may ask again with a fresh profile, MAX_RETRIES times; a
        // translation dropped while compiling is the common cause)
        let mut j = self.shared.lock();
        let n = j.t2.retries.entry(head).or_default();
        *n += 1;
        if *n < super::MAX_RETRIES {
            j.t2.tried.remove(&head);
            j.t2f_requeue(head);
        } else {
            j.t2f_done(head);
        }
        None
    }
}

/// One invocation of the function at cpu.rip (= p.head) in the interpreter, recorded into p
/// as tier2's profile records a loop (nodes by inline context, edges, counts), or its rest from
/// a call-out's return (`from`, cpu.rip its return address): Seg::Ended when it returned out of
/// the head's frame (RSP above its value at the head) or, without `callout`, reached a call
/// past MAX_DEPTH_F (the region stops there); the transfer is undone, so tier 1 runs that RET
/// or CALL with its own ring entry (§8.4). With `callout`, a call past MAX_DEPTH_F or into a
/// callee whose first step is a stop is made here and ends the run at the callee (Seg::Out,
/// §8.5; the CALL's node is marked a call-out). Seg::Pending: a request pending, undone at its
/// last transfer, not counted. Err as tier2's profile: given up (an exit, a stop, a
/// return elsewhere, a longer invocation than PROFILE_BUDGET, MAX_NODES_F nodes, another MXCSR
/// than the earlier invocations'), or a guest fault raised at cpu.rip.
///
/// # Safety
/// Guest code at cpu.rip is mapped (the run loop's contract).
unsafe fn profile_func(
    cpu: &mut CpuState,
    p: &mut Profile,
    exits: &crate::jit::native::ExitSet,
    is_exit: &dyn Fn(u64) -> bool,
    callout: bool,
    from: Option<Resume>,
) -> Result<Seg, Option<Fault>> {
    let head = p.head;
    let (rsp0, mut cur, mut steps) = match from {
        Some(r) => {
            let ctx = p.nodes[r.node as usize].ctx;
            let n = p.node(ctx, r.ra);
            p.edge(r.node, n);
            (r.rsp0, n, r.steps)
        }
        None => (cpu.gpr[reg::RSP], 0, 0),
    };
    let bits32 = cpu.bits32 == 1;
    let word = if bits32 { 4 } else { 8 };
    let slot = crate::jit::fault::profile_slot();
    if slot.is_some() {
        note_window_text();
    }
    // as tier2's profile: RIP, RSP and an indirect CALL's overwritten stack slot before the
    // last transfer
    let mut transfer: Option<(u64, u64, Option<u64>)> = None;
    let undo = |cpu: &mut CpuState, t: Option<(u64, u64, Option<u64>)>| {
        if let Some((rip, rsp, slot)) = t {
            cpu.rip = rip;
            cpu.gpr[reg::RSP] = rsp;
            if let Some(v) = slot {
                // SAFETY: the slot the CALL's push has just written.
                unsafe {
                    if bits32 {
                        (rsp.wrapping_sub(4) as *mut u32).write_unaligned(v as u32)
                    } else {
                        (rsp.wrapping_sub(8) as *mut u64).write_unaligned(v)
                    }
                };
            }
        }
    };
    loop {
        if cpu.pending_byte(0) != 0 {
            undo(cpu, transfer);
            return Ok(Seg::Pending);
        }
        let rip = cpu.rip;
        if exits.contains(rip) {
            undo(cpu, transfer);
            return Err(give_up(1, steps));
        }
        let i = match p.nodes[cur as usize].inst {
            Some(i) => i,
            None => {
                if is_exit(rip) {
                    undo(cpu, transfer);
                    return Err(give_up(2, steps));
                }
                let n = crate::jit::code_avail(rip);
                if n == 0 {
                    return Err(give_up(3, steps));
                }
                // SAFETY: n readable bytes at rip (code_avail).
                let bytes = unsafe { std::slice::from_raw_parts(rip as *const u8, n) };
                let Ok(i) = decode::decode_mode(bytes, rip, bits32) else {
                    return Err(give_up(3, steps));
                };
                if !crate::jit::exec::verified(rip)
                    || !crate::jit::exec::verified(rip + i.len as u64 - 1)
                {
                    return Err(give_up(3, steps));
                }
                if stop_op(i.op) {
                    log(format!("function {head:#x}: stops at {rip:#x} {:?}", i.op));
                    return Err(give_up(4, steps));
                }
                let node = &mut p.nodes[cur as usize];
                node.inst = Some(i);
                node.ok = lower::supported(&i, bits32);
                node.bytes[..i.len as usize].copy_from_slice(&bytes[..i.len as usize]);
                i
            }
        };
        p.nodes[cur as usize].count += 1;
        let rsp = cpu.gpr[reg::RSP];
        transfer = match i.op {
            Op::Call | Op::Jmp | Op::JmpInd | Op::Jcc | Op::Jrcxz | Op::Ret => {
                Some((rip, rsp, None))
            }
            Op::CallInd if bits32 => crate::jit::xcopy::read::<4>(rsp.wrapping_sub(word))
                .map(|b| (rip, rsp, Some(u32::from_le_bytes(b) as u64))),
            Op::CallInd => crate::jit::xcopy::read::<8>(rsp.wrapping_sub(word))
                .map(|b| (rip, rsp, Some(u64::from_le_bytes(b)))),
            _ => None,
        };
        // SAFETY: this fn's contract.
        unsafe { window_step(cpu, slot) }.map_err(Some)?;
        let ctx = p.nodes[cur as usize].ctx;
        let nctx = match i.op {
            Op::Call if bits32 && i.target == rip + i.len as u64 => ctx,
            Op::Call | Op::CallInd => {
                let mut v = p.ctxs[ctx as usize].clone();
                let deep = v.len() >= MAX_DEPTH_F;
                if callout && (deep || callee_stops(cpu.rip, bits32, exits, is_exit)) {
                    // a call-out (§8.5): made here, tier 1 runs the callee, and its return
                    // goes on from the return address in this context
                    p.nodes[cur as usize].callout = true;
                    p.steps += 1;
                    steps += 1;
                    return Ok(Seg::Out(Resume {
                        node: cur,
                        ra: rip + i.len as u64,
                        rsp,
                        rsp0,
                        steps,
                    }));
                }
                if deep {
                    // the region stops here: tier 1 makes the call and runs on from it
                    undo(cpu, transfer);
                    return end(p, cpu);
                }
                v.push(rip + i.len as u64);
                p.ctx_of(v)
            }
            Op::Ret => {
                let mut v = p.ctxs[ctx as usize].clone();
                match v.pop() {
                    Some(ra) if ra == cpu.rip => p.ctx_of(v),
                    None if cpu.gpr[reg::RSP] > rsp0 => {
                        undo(cpu, transfer);
                        return end(p, cpu);
                    }
                    _ => {
                        undo(cpu, transfer);
                        return Err(give_up(6, steps));
                    }
                }
            }
            _ => ctx,
        };
        let next = p.node(nctx, cpu.rip);
        p.edge(cur, next);
        p.steps += 1;
        steps += 1;
        if steps >= PROFILE_BUDGET || p.nodes.len() > MAX_NODES_F {
            undo(cpu, transfer);
            return Err(give_up(7, steps));
        }
        cur = next;
    }
}

/// An invocation ended (profile_func): counted, MXCSR the same as the earlier ones'.
fn end(p: &mut Profile, cpu: &CpuState) -> Result<Seg, Option<Fault>> {
    if p.iters != 0 && p.mxcsr != cpu.mxcsr {
        return Err(give_up(7, 0));
    }
    p.iters += 1;
    p.mxcsr = cpu.mxcsr;
    Ok(Seg::Ended)
}

/// Instructions a function profile stops at (it gives the head up).
fn stop_op(op: Op) -> bool {
    matches!(
        op,
        Op::Int
            | Op::Int3
            | Op::Syscall
            | Op::Ud2
            | Op::Hlt
            | Op::FarJmp
            | Op::FarCall
            | Op::Retf
            | Op::LoadSeg
            | Op::Clflush
    )
}

/// A callee at `a` whose first step would stop a function profile: an exit (a native
/// boundary, a system call's), a place tier 2 stops at (Jit::t2_stops_at: a native binding, an
/// ARM64EC page), or an instruction stop_op takes.
fn callee_stops(
    a: u64,
    bits32: bool,
    exits: &crate::jit::native::ExitSet,
    is_exit: &dyn Fn(u64) -> bool,
) -> bool {
    if exits.contains(a) || is_exit(a) {
        return true;
    }
    let n = crate::jit::code_avail(a);
    if n == 0 {
        return false;
    }
    // SAFETY: n readable bytes at a (code_avail).
    let bytes = unsafe { std::slice::from_raw_parts(a as *const u8, n) };
    decode::decode_mode(bytes, a, bits32).is_ok_and(|i| stop_op(i.op))
}
#[cfg(test)]
mod tests {
    use super::super::super::{Config, Jit};
    use super::{F_REARMS, REARM};
    use std::sync::atomic::Ordering::Relaxed;
    #[test]
    fn t2f_stub_resets_across_fifo_replace_cache() {
        let mut j = Jit::new(Config {
            cache_units: 2,
            cache_reclaim: true,
            call_cont: true,
            tier2_func: true,
            t2func_callout: true,
            tier2: 32,
            cache_bytes: 4 << 20,
            ..Config::default()
        });
        let off = if j.cfg.carrier_on() { 2 } else { 0 };
        let stub_bytes = 4 * (off + 2);
        let c0 = j.cache.cursor();
        let s0 = j.t2f_stub();
        assert!(s0 != 0 && s0 == c0 && j.t2.rstub == s0 && j.cache.cursor() >= c0 + stub_bytes);
        j.replace_cache();
        assert_eq!(j.t2.rstub, 0);
        j.replace_cache();
        assert_eq!(j.t2.rstub, 0);
        let at = j.cache.cursor();
        let s2 = j.t2f_stub();
        let after = j.cache.cursor();
        assert_ne!(s2, 0);
        assert_eq!(s2, at);
        assert_eq!(j.t2.rstub, s2);
        assert!(after >= at + stub_bytes);
        let b = at + 4 * (off + 1);
        let code = (super::T2F_RESUME << 2 | super::EXIT_FAULT) as u32;
        let p = s2 as *const u32;
        // SAFETY: `s2` is a 4-byte-aligned address in `j.cache` with `off + 2` just-emitted u32 words.
        let (mov, br) = unsafe { (p.add(off).read(), p.add(off + 1).read()) };
        assert_eq!(mov, 0xD280_0000 | code << 5 | 17);
        assert_eq!(br, super::a64::b_word(b, j.stubs.exit));
        assert_eq!((j.t2f_stub(), j.cache.cursor()), (s2, after));
        j.replace_cache();
        assert_eq!(j.t2.rstub, 0);
    }

    /// §6: a second thread whose counter of a head runs out while another
    /// thread profiles that head gets no want: its counter is re-armed, the first thread's
    /// profile stays in flight.
    #[test]
    fn a_second_thread_at_a_tripped_counter_is_re_armed() {
        let mut j = Jit::new(Config {
            tier2: 32,
            tier2_func: true,
            ..Config::default()
        });
        j.t2.fslots.insert(0x2000, 5);
        let epoch = j.epoch;
        j.t2.inflight.insert(0x2000, epoch);
        j.t2f_counter(5).store(-1, Relaxed);
        let rearms = F_REARMS.load(Relaxed);
        assert!(j.t2_func_wants(0x2000, epoch).is_none(), "a second want");
        assert_eq!(j.t2f_counter(5).load(Relaxed), REARM, "not re-armed");
        assert!(F_REARMS.load(Relaxed) > rearms);
        assert!(j.t2_in_flight(0x2000), "the first thread's profile left");
    }
}

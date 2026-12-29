// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! K6 slice 4: the suspend handshake (SIGUSR1) and the exit signal (SIGQUIT) as one state
//! machine (docs/designs/k6-threads-signals.md §8).
//!
//! Before, three layers each installed or patched a handler: the x86 emulator's own SIGUSR1 and
//! SIGQUIT handlers in front of Wine's (`sigaction` chaining; the safe point: a thread in
//! translated code is suspended at the next block boundary with an exact x86 context), K3's
//! deferral inside the dispatcher lock (engine patch 0064) and Wine's `usr1_handler` (context in
//! or out of a syscall, `wait_suspend`) / `quit_handler` (exit park 0068, abort). Now Wine's
//! handler is the only one; it runs [`dispatch`]:
//!
//! ```text
//! SIGUSR1, SIGQUIT: emulator hook (lane patch k6c 0001, __wine_set_emulator_suspend_handler):
//!                     handled (deferred to a safe point or past the translation lock, or it ran
//!                     the rest itself around its own context work) -> done
//!                   rest:
//!                     K3: inside the dispatcher lock -> deferred, done
//!   SIGUSR1:          inside a syscall? -> context from the syscall frame, wait_suspend, set
//!                     else             -> context from the signal frame, wait_suspend, restore
//!   SIGQUIT:          exit park (0068: parks for good when the process is exiting)
//!                     not inside a syscall -> user-mode abort (never returns)
//!                     abort_thread (never returns)
//! ```
//!
//! Each stage that touches Wine's or the emulator's state is a C callback ([`SuspendOps`]). The
//! emulator's hook gets a continuation (`cont(arg)`) that runs the rest; in Rust mode that is
//! [`vmm_suspend_rest`].
//!
//! Switch `VMMATE_NT_SUSPEND`: unset/0 Wine's C order, 1 this one, `verify` Wine's order with
//! every stage recorded ([`SuspendTrace`]) and [`vmm_suspend_replay`] running this order against the
//! recording (before a stage that never returns, and at the end); a difference is a `suspend`
//! fault rule mismatch. Async-signal-safe: no locks, no allocation.

use core::ffi::c_void;
use core::sync::atomic::{AtomicU8, Ordering};

/// 0 Wine's order, 1 Rust's, 2 verify ([`super::parse_mode`] of `VMMATE_NT_SUSPEND`).
static MODE: AtomicU8 = AtomicU8::new(0);

/// Called once from `vmm_nt_install` (table 0).
pub fn set_mode(m: u8) {
    MODE.store(m, Ordering::Relaxed);
}

/// The suspend order mode: 0 Wine, 1 Rust, 2 verify.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_suspend_mode() -> u32 {
    MODE.load(Ordering::Relaxed) as u32
}

/// Host signal numbers (Darwin; Linux where they differ).
pub mod sig {
    pub const SIGQUIT: i32 = 3;
    #[cfg(target_vendor = "apple")]
    pub const SIGUSR1: i32 = 30;
    #[cfg(not(target_vendor = "apple"))]
    pub const SIGUSR1: i32 = 10;
}

/// Stages (the C callbacks), as recorded in a [`SuspendTrace`].
pub mod stage {
    /// The emulator's suspend hook: 1 handled (deferred, or the rest ran inside it).
    pub const EMU: u32 = 1;
    /// The emulator's hook ran the rest (its continuation), inside its own context work.
    pub const CONT: u32 = 2;
    /// K3's deferral inside the dispatcher lock (`vmm_sync_defer_signal`): 1 deferred.
    pub const K3_DEFER: u32 = 3;
    /// `is_inside_syscall` of the (possibly emulator-edited) signal frame: 1 inside. A thread with no
    /// syscall frame yet (still in its unix start, before `signal_start_thread`) is inside: a SIGQUIT
    /// there aborts in place (K8a; before, the user-mode abort ran through a NULL frame).
    pub const IN_SYSCALL: u32 = 4;
    /// SIGUSR1 inside a syscall: NtGetContextThread, `wait_suspend`, NtSetContextThread.
    pub const WAIT_SYSCALL: u32 = 5;
    /// SIGUSR1 in user code: `save_context`, `wait_suspend`, `restore_context`.
    pub const WAIT_USER: u32 = 6;
    /// SIGQUIT: patch 0068's exit park (returns when the process is not exiting).
    pub const EXIT_PARK: u32 = 7;
    /// SIGQUIT outside a syscall: `user_mode_abort_thread` (never returns).
    pub const ABORT_USER: u32 = 8;
    /// SIGQUIT: `abort_thread(0)` (never returns).
    pub const ABORT: u32 = 9;
}

/// The C callbacks (`struct vmm_suspend_ops`). `cx` is the handler's own state.
#[repr(C)]
pub struct SuspendOps {
    pub size: u32,
    /// The emulator's hook; it may call the continuation, which runs [`vmm_suspend_rest`] (Rust
    /// mode) with the same `cx`.
    pub emulator: unsafe extern "C" fn(cx: *mut c_void) -> u32,
    pub k3_defer: unsafe extern "C" fn(cx: *mut c_void) -> u32,
    pub in_syscall: unsafe extern "C" fn(cx: *mut c_void) -> u32,
    pub wait_syscall: unsafe extern "C" fn(cx: *mut c_void),
    pub wait_user: unsafe extern "C" fn(cx: *mut c_void),
    pub exit_park: unsafe extern "C" fn(cx: *mut c_void),
    pub abort_user: unsafe extern "C" fn(cx: *mut c_void),
    pub abort: unsafe extern "C" fn(cx: *mut c_void),
}

/// What the order needs from a stage executor: the C table, or a replay.
pub trait Stages {
    /// The emulator's hook. An executor whose hook runs the rest calls [`rest`] itself.
    fn emulator(&mut self, sig: i32) -> bool;
    fn k3_defer(&mut self) -> bool;
    fn in_syscall(&mut self) -> bool;
    fn wait_syscall(&mut self);
    fn wait_user(&mut self);
    fn exit_park(&mut self);
    fn abort_user(&mut self);
    fn abort(&mut self);
}

/// The whole order for `sig`.
pub fn dispatch<S: Stages>(sig: i32, s: &mut S) {
    if s.emulator(sig) {
        return;
    }
    rest(sig, s);
}

/// Everything after the emulator's hook (its continuation).
pub fn rest<S: Stages>(sig: i32, s: &mut S) {
    if s.k3_defer() {
        return;
    }
    match sig {
        sig::SIGUSR1 => {
            if s.in_syscall() {
                s.wait_syscall();
            } else {
                s.wait_user();
            }
        }
        sig::SIGQUIT => {
            s.exit_park();
            if !s.in_syscall() {
                s.abort_user();
            }
            s.abort();
        }
        _ => {}
    }
}

/// The C table as [`Stages`].
struct Ffi<'a> {
    ops: &'a SuspendOps,
    cx: *mut c_void,
}

impl Stages for Ffi<'_> {
    fn emulator(&mut self, _sig: i32) -> bool {
        // SAFETY: the C table's contract (vmm_suspend_dispatch).
        unsafe { (self.ops.emulator)(self.cx) != 0 }
    }
    fn k3_defer(&mut self) -> bool {
        // SAFETY: as above.
        unsafe { (self.ops.k3_defer)(self.cx) != 0 }
    }
    fn in_syscall(&mut self) -> bool {
        // SAFETY: as above.
        unsafe { (self.ops.in_syscall)(self.cx) != 0 }
    }
    fn wait_syscall(&mut self) {
        // SAFETY: as above.
        unsafe { (self.ops.wait_syscall)(self.cx) }
    }
    fn wait_user(&mut self) {
        // SAFETY: as above.
        unsafe { (self.ops.wait_user)(self.cx) }
    }
    fn exit_park(&mut self) {
        // SAFETY: as above.
        unsafe { (self.ops.exit_park)(self.cx) }
    }
    fn abort_user(&mut self) {
        // SAFETY: as above.
        unsafe { (self.ops.abort_user)(self.cx) }
    }
    fn abort(&mut self) {
        // SAFETY: as above.
        unsafe { (self.ops.abort)(self.cx) }
    }
}

fn table(ops: *const SuspendOps) -> Option<&'static SuspendOps> {
    // SAFETY: caller contract of the entries below (a static table).
    let ops = unsafe { &*ops };
    // an older glue: never reached (the header and the crate ship together)
    ((ops.size as usize) >= core::mem::size_of::<SuspendOps>()).then_some(ops)
}

/// The SIGUSR1/SIGQUIT handlers' entry (VMMATE_NT_SUSPEND=1).
///
/// # Safety
/// `ops` is a valid static table; every callback may be called with `cx`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_suspend_dispatch(sig: i32, ops: *const SuspendOps, cx: *mut c_void) {
    if let Some(ops) = table(ops) {
        dispatch(sig, &mut Ffi { ops, cx });
    }
}

/// The emulator hook's continuation in Rust mode: the stages after the hook.
///
/// # Safety
/// As [`vmm_suspend_dispatch`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_suspend_rest(sig: i32, ops: *const SuspendOps, cx: *mut c_void) {
    if let Some(ops) = table(ops) {
        rest(sig, &mut Ffi { ops, cx });
    }
}

/// One stage Wine's order called (`struct vmm_suspend_event`).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Event {
    pub stage: u32,
    pub result: u32,
}

pub const TRACE_EVENTS: usize = 12;

/// The stages of one signal in Wine's order (`struct vmm_suspend_trace`); zeroed by the handler.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct SuspendTrace {
    pub n: u32,
    pub checked: u32,
    pub ev: [Event; TRACE_EVENTS],
}

/// Verify mode, before a stage: records it; returns its slot ([`TRACE_EVENTS`] when full: the
/// replay then reports a difference).
///
/// # Safety
/// `t` is valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_suspend_trace(t: *mut SuspendTrace, stage: u32) -> u32 {
    // SAFETY: caller contract.
    let t = unsafe { &mut *t };
    let i = t.n as usize;
    if i >= TRACE_EVENTS {
        t.n = TRACE_EVENTS as u32 + 1;
        return TRACE_EVENTS as u32;
    }
    t.ev[i] = Event { stage, result: 0 };
    t.n += 1;
    i as u32
}

/// Verify mode, after a stage: its result.
///
/// # Safety
/// `t` is valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_suspend_trace_end(t: *mut SuspendTrace, slot: u32, result: u32) {
    // SAFETY: caller contract.
    let t = unsafe { &mut *t };
    if let Some(e) = t.ev.get_mut(slot as usize) {
        e.result = result;
    }
}

/// Plays a recorded trace back to the order. `upto`: the number of events recorded so far
/// (a replay before a stage that never returns stops there).
struct Replay<'a> {
    t: &'a SuspendTrace,
    n: usize,
    pos: usize,
    diff: u32,
}

impl Replay<'_> {
    fn next(&mut self, stage: u32) -> Option<Event> {
        if self.diff != 0 {
            return None;
        }
        let e = (self.pos < self.n).then(|| self.t.ev[self.pos]);
        self.pos += 1;
        match e {
            Some(e) if e.stage == stage => Some(e),
            // the recording ends here (a replay before a stage that never returns): stop
            None if self.pos > self.n => None,
            _ => {
                self.diff = self.pos as u32;
                None
            }
        }
    }
    fn peek(&self, stage: u32) -> bool {
        self.diff == 0 && self.pos < self.n && self.t.ev[self.pos].stage == stage
    }
}

impl Stages for Replay<'_> {
    fn emulator(&mut self, sig: i32) -> bool {
        let Some(e) = self.next(stage::EMU) else {
            return true;
        };
        if self.peek(stage::CONT) {
            self.pos += 1;
            rest(sig, self);
        }
        e.result != 0
    }
    fn k3_defer(&mut self) -> bool {
        self.next(stage::K3_DEFER).is_none_or(|e| e.result != 0)
    }
    fn in_syscall(&mut self) -> bool {
        self.next(stage::IN_SYSCALL).is_some_and(|e| e.result != 0)
    }
    fn wait_syscall(&mut self) {
        self.next(stage::WAIT_SYSCALL);
    }
    fn wait_user(&mut self) {
        self.next(stage::WAIT_USER);
    }
    fn exit_park(&mut self) {
        self.next(stage::EXIT_PARK);
    }
    fn abort_user(&mut self) {
        self.next(stage::ABORT_USER);
    }
    fn abort(&mut self) {
        self.next(stage::ABORT);
    }
}

/// Replays `t` against the order: 0 when it called the same stages in the same nesting and
/// ended where Wine ended (or, `partial`, did not go past the recording), else 1 + the index of
/// the first differing stage.
pub fn replay(sig: i32, t: &SuspendTrace, partial: bool) -> u32 {
    let n = t.n as usize;
    if n > TRACE_EVENTS {
        return TRACE_EVENTS as u32;
    }
    let mut r = Replay {
        t,
        n,
        pos: 0,
        diff: 0,
    };
    dispatch(sig, &mut r);
    if r.diff == 0 && r.pos < n {
        r.diff = r.pos as u32 + 1; // Rust's order stopped before Wine's
    }
    if r.diff == 0 && r.pos > n && !partial {
        r.diff = n as u32 + 1; // Rust's order went on where Wine's ended
    }
    r.diff
}

/// Verify mode: compares this order with Wine's recorded in `t` (once per signal; `partial`
/// before a stage that never returns). A difference is counted and logged as a `suspend`
/// mismatch (Wine's `sig << 32 | stage`, 1 + Rust's position). Returns 0 when equal.
///
/// # Safety
/// `t` is valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_suspend_replay(sig: i32, t: *mut SuspendTrace, partial: u32) -> u32 {
    // SAFETY: caller contract.
    let t = unsafe { &mut *t };
    if t.checked != 0 {
        return 0;
    }
    t.checked = 1;
    let d = replay(sig, t, partial != 0);
    if d != 0 {
        let i = (d as usize - 1).min(TRACE_EVENTS - 1);
        let wine = (sig as u64) << 32 | t.ev[i].stage as u64;
        super::vmm_fault_mismatch(super::KIND_SUSPEND, wine, d as u64);
    }
    d
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec::Vec;

    /// A scripted executor: answers per stage, records the calls. `emu_cont`: the emulator's
    /// hook runs the rest itself (as the x86 emulator does for a thread at a safe point or in
    /// native code) and reports handled.
    #[derive(Default)]
    struct Script {
        emu: bool,
        emu_cont: bool,
        k3: bool,
        sys: bool,
        calls: Vec<u32>,
        sig: i32,
    }

    impl Stages for Script {
        fn emulator(&mut self, sig: i32) -> bool {
            self.calls.push(stage::EMU);
            self.sig = sig;
            if self.emu_cont {
                self.calls.push(stage::CONT);
                rest(sig, self);
                return true;
            }
            self.emu
        }
        fn k3_defer(&mut self) -> bool {
            self.calls.push(stage::K3_DEFER);
            self.k3
        }
        fn in_syscall(&mut self) -> bool {
            self.calls.push(stage::IN_SYSCALL);
            self.sys
        }
        fn wait_syscall(&mut self) {
            self.calls.push(stage::WAIT_SYSCALL);
        }
        fn wait_user(&mut self) {
            self.calls.push(stage::WAIT_USER);
        }
        fn exit_park(&mut self) {
            self.calls.push(stage::EXIT_PARK);
        }
        fn abort_user(&mut self) {
            self.calls.push(stage::ABORT_USER);
        }
        fn abort(&mut self) {
            self.calls.push(stage::ABORT);
        }
    }

    fn run(sig: i32, s: Script) -> Vec<u32> {
        let mut s = s;
        dispatch(sig, &mut s);
        s.calls
    }

    use stage::*;

    #[test]
    fn suspend_order() {
        // a plain thread in user code / in a syscall
        assert_eq!(
            run(sig::SIGUSR1, Script::default()),
            [EMU, K3_DEFER, IN_SYSCALL, WAIT_USER]
        );
        let sys = Script {
            sys: true,
            ..Default::default()
        };
        assert_eq!(
            run(sig::SIGUSR1, sys),
            [EMU, K3_DEFER, IN_SYSCALL, WAIT_SYSCALL]
        );
        // the emulator defers (translated code, the translation lock): nothing else runs
        let emu = Script {
            emu: true,
            ..Default::default()
        };
        assert_eq!(run(sig::SIGUSR1, emu), [EMU]);
        // the emulator presents the guest context and runs the rest inside
        let cont = Script {
            emu_cont: true,
            ..Default::default()
        };
        assert_eq!(
            run(sig::SIGUSR1, cont),
            [EMU, CONT, K3_DEFER, IN_SYSCALL, WAIT_USER]
        );
        // K3 holds the dispatcher lock: deferred
        let k3 = Script {
            k3: true,
            ..Default::default()
        };
        assert_eq!(run(sig::SIGUSR1, k3), [EMU, K3_DEFER]);
    }

    #[test]
    fn quit_order() {
        assert_eq!(
            run(sig::SIGQUIT, Script::default()),
            [EMU, K3_DEFER, EXIT_PARK, IN_SYSCALL, ABORT_USER, ABORT]
        );
        let sys = Script {
            sys: true,
            ..Default::default()
        };
        assert_eq!(
            run(sig::SIGQUIT, sys),
            [EMU, K3_DEFER, EXIT_PARK, IN_SYSCALL, ABORT]
        );
        let emu = Script {
            emu: true,
            ..Default::default()
        };
        assert_eq!(run(sig::SIGQUIT, emu), [EMU]);
    }

    fn trace(ev: &[(u32, u32)]) -> SuspendTrace {
        let mut t = SuspendTrace::default();
        for &(s, r) in ev {
            // SAFETY: a live trace.
            let i = unsafe { vmm_suspend_trace(&mut t, s) };
            // SAFETY: as above.
            unsafe { vmm_suspend_trace_end(&mut t, i, r) };
        }
        t
    }

    #[test]
    fn replay_matches_wines_orders() {
        let usr1 = sig::SIGUSR1;
        for ev in [
            &[(EMU, 0), (K3_DEFER, 0), (IN_SYSCALL, 0), (WAIT_USER, 0)][..],
            &[(EMU, 0), (K3_DEFER, 0), (IN_SYSCALL, 1), (WAIT_SYSCALL, 0)],
            &[(EMU, 1)],
            &[(EMU, 0), (K3_DEFER, 1)],
            &[
                (EMU, 1),
                (CONT, 0),
                (K3_DEFER, 0),
                (IN_SYSCALL, 1),
                (WAIT_SYSCALL, 0),
            ],
            &[(EMU, 1), (CONT, 0), (K3_DEFER, 1)],
        ] {
            assert_eq!(replay(usr1, &trace(ev), false), 0, "{ev:?}");
        }
        let quit = sig::SIGQUIT;
        let full = [
            (EMU, 0),
            (K3_DEFER, 0),
            (EXIT_PARK, 0),
            (IN_SYSCALL, 0),
            (ABORT_USER, 0),
        ];
        // before the user-mode abort (never returns): a partial replay up to it
        assert_eq!(replay(quit, &trace(&full), true), 0);
        assert_eq!(replay(quit, &trace(&full[..3]), true), 0);
        assert_ne!(replay(quit, &trace(&full), false), 0);
    }

    #[test]
    fn replay_reports_differences() {
        let usr1 = sig::SIGUSR1;
        // Wine waited in user mode although the frame was inside a syscall
        let t = trace(&[(EMU, 0), (K3_DEFER, 0), (IN_SYSCALL, 1), (WAIT_USER, 0)]);
        assert_eq!(replay(usr1, &t, false), 4);
        // Wine skipped K3's deferral
        let t = trace(&[(EMU, 0), (IN_SYSCALL, 0), (WAIT_USER, 0)]);
        assert_eq!(replay(usr1, &t, false), 2);
        // Wine went on after a deferral
        let t = trace(&[(EMU, 0), (K3_DEFER, 1), (IN_SYSCALL, 0)]);
        assert_eq!(replay(usr1, &t, false), 3);
        // Wine's order stopped early (a full replay)
        let t = trace(&[(EMU, 0), (K3_DEFER, 0)]);
        assert_ne!(replay(usr1, &t, false), 0);
        // an overflowing trace never compares equal
        let mut t = trace(&[(EMU, 0); TRACE_EVENTS]);
        // SAFETY: a live trace.
        unsafe { vmm_suspend_trace(&mut t, EMU) };
        assert_ne!(replay(usr1, &t, false), 0);
    }

    #[test]
    fn replay_is_checked_once() {
        let mut t = trace(&[(EMU, 0), (IN_SYSCALL, 0)]);
        // SAFETY: a live trace.
        assert_ne!(unsafe { vmm_suspend_replay(sig::SIGUSR1, &mut t, 0) }, 0);
        // SAFETY: as above.
        assert_eq!(unsafe { vmm_suspend_replay(sig::SIGUSR1, &mut t, 0) }, 0);
    }

    #[test]
    fn ops_table_size_checked() {
        assert_eq!(core::mem::size_of::<SuspendOps>(), 9 * 8);
        assert_eq!(core::mem::size_of::<SuspendTrace>(), 8 + 8 * TRACE_EVENTS);
    }
}

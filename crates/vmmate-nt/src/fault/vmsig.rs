// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! J1 (docs/designs/j1-vm-sigmask.md): `virtual_mutex` holds without
//! `pthread_sigmask`.
//!
//! Wine blocks `server_block_set` around every hold of ntdll's `virtual_mutex` (two system
//! calls, about 360 ns) so that no handler suspends the thread, moves it out of its system call
//! or re-enters the view tree while the mutex is held. Engine patch arm64ec/0092 replaces the
//! mask with a per-thread section depth, as Windows' APC-disable counter and FEX's
//! `DeferredSignalRefCount` do: [`enter`] before every lock of the mutex, [`leave`] after
//! every unlock. While the depth is above 0, the handlers of the `server_block_set` signals that
//! ntdll handles ([`DEFERRED`]: SIGUSR1 suspend, SIGUSR2 set-context, SIGINT Ctrl-C) call
//! [`defer`] first, which records the signal and returns. The outermost [`leave`] raises
//! each recorded signal again on the thread itself. SIGQUIT is not ours: K8c defers it at every
//! ntdll lock, virtual_mutex included.
//!
//! The state is pthread TSD (async-signal-safe on Darwin): the depth (with the depth [`mark`]
//! saw when ntdll set its `__TRY` jump buffer, K8d's `vmm_held_jmp` for this count), and one
//! pending word per deferred signal. A fault that leaves holds through the jump buffer, or back
//! to user mode, puts the depth back ([`fault`]), so the thread's signals are not held for good. The thread and its own handlers are the only writers. A handler only ever
//! sets a pending word to the constant 1 and never changes the depth except through balanced
//! sections of its own. [`leave`] stores the new depth first and reads the pending words after
//! that: a signal before the store is recorded and seen, one after it finds depth 0 and is
//! handled at once (the order in `sync::signals`).
//!
//! `VMMATE_RUST_VM_SIGDEFER=0` (or `off`) is the kill switch: no keys are made, [`defer`]
//! returns 0 and ntdll keeps Wine's mask. Every entry is async-signal-safe except [`init`].

use core::sync::atomic::{AtomicU64, Ordering};

/// The deferred signals, in the order of their pending keys.
pub const DEFERRED: [i32; 3] = [libc::SIGUSR1, libc::SIGUSR2, libc::SIGINT];

/// The keys: the depth word's in bits 0..15, then one 15-bit field per [`DEFERRED`] signal, | `MADE` once
/// created; 0 before (and for good with the switch off).
static KEYS: AtomicU64 = AtomicU64::new(0);
const MADE: u64 = 1 << 63;
const FIELD: u32 = 15;
const FIELD_MASK: u64 = (1 << FIELD) - 1;
const NKEYS: usize = 1 + DEFERRED.len();
/// The depth word: the depth in the low half, the depth at the last [`mark`] in the high one.
const LOW: usize = 0xffff_ffff;

fn key(v: u64, i: usize) -> libc::pthread_key_t {
    (v >> (FIELD * i as u32) & FIELD_MASK) as libc::pthread_key_t
}

#[inline]
fn keys() -> Option<u64> {
    let v = KEYS.load(Ordering::Acquire);
    (v & MADE != 0).then_some(v)
}

#[inline]
fn get(k: libc::pthread_key_t) -> usize {
    // SAFETY: a key made by init(); TSD access is async-signal-safe on Darwin.
    unsafe { libc::pthread_getspecific(k) as usize }
}

#[inline]
fn set(k: libc::pthread_key_t, v: usize) {
    // SAFETY: as above, a store into this thread's own slot.
    unsafe { libc::pthread_setspecific(k, core::ptr::without_provenance::<libc::c_void>(v)) };
}

/// The switch's value: unset or anything but `0`/`off` is on.
pub fn switch_on(v: Option<&[u8]>) -> bool {
    !matches!(v.map(crate::config::trim), Some(b"0" | b"off"))
}

/// Creates the keys (once; never from a signal handler). False when they cannot be made, so the
/// caller keeps Wine's mask.
#[allow(
    clippy::unnecessary_cast,
    reason = "pthread_key_t is a u64 on Darwin, a u32 on Linux"
)]
pub fn init() -> bool {
    if keys().is_some() {
        return true;
    }
    let mut k: [libc::pthread_key_t; NKEYS] = [0; NKEYS];
    for i in 0..NKEYS {
        // SAFETY: plain libc call, no destructor.
        let failed = unsafe { libc::pthread_key_create(&mut k[i], None) } != 0;
        if failed || k[i] as u64 > FIELD_MASK {
            let made = if failed { i } else { i + 1 };
            for &key in &k[..made] {
                // SAFETY: our unused keys.
                unsafe { libc::pthread_key_delete(key) };
            }
            return false;
        }
    }
    let packed = k
        .iter()
        .enumerate()
        .fold(MADE, |v, (i, &key)| v | (key as u64) << (FIELD * i as u32));
    if KEYS
        .compare_exchange(0, packed, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        for key in k {
            // SAFETY: our unused keys (another thread's set won).
            unsafe { libc::pthread_key_delete(key) };
        }
    }
    true
}

/// Before a lock of `virtual_mutex` (a signal while waiting for it is deferred too).
#[inline]
pub fn enter() {
    if let Some(v) = keys() {
        let d = key(v, 0);
        set(d, get(d) + 1);
    }
}

/// After an unlock of `virtual_mutex`; the outermost one raises the deferred signals again.
#[inline]
pub fn leave() {
    let Some(v) = keys() else { return };
    let d = key(v, 0);
    let w = get(d);
    if w & LOW == 0 {
        return;
    }
    set(d, w - 1);
    // read only now: a record made before the store is seen, none can be made after it
    if (w - 1) & LOW == 0 {
        reraise_pending(v);
    }
}

#[inline]
fn reraise_pending(v: u64) {
    if (1..NKEYS).any(|i| get(key(v, i)) != 0) {
        reraise(v);
    }
}

#[cold]
fn reraise(v: u64) {
    for (i, &sig) in DEFERRED.iter().enumerate() {
        let k = key(v, i + 1);
        if get(k) != 0 {
            set(k, 0);
            // SAFETY: a signal to the calling thread.
            unsafe { libc::pthread_kill(libc::pthread_self(), sig) };
        }
    }
}

/// The calling thread's section depth (0 with the switch off).
pub fn depth() -> usize {
    keys().map_or(0, |v| get(key(v, 0)) & LOW)
}

/// ntdll set a `__TRY` jump buffer: a fault caught by it puts the depth back to this one.
pub fn mark() {
    if let Some(v) = keys() {
        let d = key(v, 0);
        let n = get(d) & LOW;
        set(d, n | n << 32);
    }
}

/// From the SIGSEGV/SIGBUS handler, for a fault inside a system call that leaves its holds: to
/// its `__TRY`'s handler (the depth [`mark`] saw) or back to user mode (`to_user`: 0). The
/// virtual_mutex holds themselves stay taken (K8e L5); this only stops the thread's signals
/// from being held for good. Signals recorded meanwhile are raised again at depth 0 (they stay
/// pending under the handler's mask until its sigreturn).
pub fn fault(to_user: bool) {
    let Some(v) = keys() else { return };
    let d = key(v, 0);
    let w = get(d);
    let n = if to_user { 0 } else { (w >> 32).min(w & LOW) };
    set(d, n | (w >> 32) << 32);
    if n == 0 {
        reraise_pending(v);
    }
}

/// From a signal handler: 1 when the thread is inside a `virtual_mutex` hold and `sig` is one
/// of [`DEFERRED`] (recorded, raised again by the outermost [`leave`]); 0 to handle it now.
pub fn defer(sig: i32) -> i32 {
    let Some(v) = keys() else { return 0 };
    let Some(i) = DEFERRED.iter().position(|&s| s == sig) else {
        return 0;
    };
    if get(key(v, 0)) & LOW == 0 {
        return 0;
    }
    set(key(v, i + 1), 1);
    1
}

/// `virtual_init`, once before the first hold: reads `VMMATE_RUST_VM_SIGDEFER` and makes the
/// keys. 1: the holds skip the mask and call [`vmm_vm_sig_enter`] / [`vmm_vm_sig_leave`];
/// 0: Wine's mask (switch off, or no keys).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_vm_sig_init() -> i32 {
    // SAFETY: getenv with a NUL-terminated name, read before other threads exist.
    let p = unsafe { libc::getenv(c"VMMATE_RUST_VM_SIGDEFER".as_ptr()) };
    let v = (!p.is_null()).then(|| {
        // SAFETY: getenv returned a NUL-terminated string.
        unsafe { core::ffi::CStr::from_ptr(p) }.to_bytes()
    });
    (switch_on(v) && init()) as i32
}

/// Before ntdll locks `virtual_mutex` (section or plain lock). Async-signal-safe.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_vm_sig_enter() {
    enter();
}

/// After ntdll unlocks `virtual_mutex`. Async-signal-safe.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_vm_sig_leave() {
    leave();
}

/// First in ntdll's SIGUSR1, SIGUSR2 and SIGINT handlers: 1 deferred (return at once).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_vm_sig_defer(sig: i32) -> i32 {
    defer(sig)
}

/// `ntdll_set_exception_jmp_buf` with a buffer: see [`mark`]. Async-signal-safe.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_vm_sig_mark() {
    mark();
}

/// `handle_syscall_fault`: see [`fault`]. Async-signal-safe.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_vm_sig_fault(to_user: i32) {
    fault(to_user != 0);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicU64};
    use std::time::{Duration, Instant};

    /// The tests that install the SIGINT handler (no other test of this crate handles SIGINT).
    static SERIAL: Mutex<()> = Mutex::new(());

    static HANDLED: AtomicU64 = AtomicU64::new(0);

    extern "C" fn on_int(sig: i32) {
        if defer(sig) == 0 {
            HANDLED.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// Installs [`on_int`] for SIGINT; the old action back on drop.
    struct IntHandler(libc::sigaction);

    impl IntHandler {
        fn new() -> Self {
            assert!(init());
            // SAFETY: plain C data; zeroed is a valid value.
            let mut old: libc::sigaction = unsafe { core::mem::zeroed() };
            // SAFETY: `sa` is plain C data with a valid extern "C" handler.
            unsafe {
                let mut sa: libc::sigaction = core::mem::zeroed();
                sa.sa_sigaction = on_int as extern "C" fn(i32) as usize;
                sa.sa_flags = libc::SA_RESTART;
                libc::sigemptyset(&mut sa.sa_mask);
                assert_eq!(libc::sigaction(libc::SIGINT, &sa, &mut old), 0);
            }
            IntHandler(old)
        }
    }

    impl Drop for IntHandler {
        fn drop(&mut self) {
            // SAFETY: restores the action this test replaced.
            unsafe { libc::sigaction(libc::SIGINT, &self.0, core::ptr::null_mut()) };
        }
    }

    fn raise_int() {
        // SAFETY: a signal to the calling thread, whose handler is installed.
        unsafe { libc::pthread_kill(libc::pthread_self(), libc::SIGINT) };
    }

    #[test]
    fn switch_values() {
        assert!(switch_on(None));
        assert!(switch_on(Some(b"1")));
        assert!(switch_on(Some(b"")));
        assert!(!switch_on(Some(b"0")));
        assert!(!switch_on(Some(b"off")));
        assert!(!switch_on(Some(b" 0 ")));
    }

    #[test]
    fn depth_nests_and_defer_follows_it() {
        assert!(init());
        std::thread::spawn(|| {
            assert_eq!(depth(), 0);
            assert_eq!(defer(libc::SIGUSR1), 0, "outside a hold: handle now");
            enter();
            enter();
            assert_eq!(depth(), 2);
            for sig in [
                libc::SIGQUIT,
                libc::SIGSEGV,
                libc::SIGBUS,
                libc::SIGALRM,
                libc::SIGCHLD,
            ] {
                assert_eq!(defer(sig), 0, "signal {sig} is never deferred here");
            }
            leave();
            assert_eq!(depth(), 1);
            leave();
            assert_eq!(depth(), 0);
            leave();
            assert_eq!(depth(), 0, "an unbalanced leave stays at 0");
            assert_eq!(defer(libc::SIGUSR2), 0);
        })
        .join()
        .unwrap();
    }

    #[test]
    fn a_fault_puts_the_depth_back() {
        assert!(init());
        std::thread::spawn(|| {
            enter();
            mark();
            enter();
            enter();
            assert_eq!(depth(), 3);
            fault(false);
            assert_eq!(depth(), 1, "to the __TRY's depth");
            leave();
            assert_eq!(depth(), 0);
            enter();
            enter();
            fault(true);
            assert_eq!(depth(), 0, "back to user mode");
            // a stale mark above the current depth never raises it
            enter();
            enter();
            mark();
            leave();
            leave();
            fault(false);
            assert_eq!(depth(), 0);
        })
        .join()
        .unwrap();
    }

    #[test]
    fn a_mark_left_behind_never_defers_at_depth_0() {
        assert!(init());
        std::thread::spawn(|| {
            enter();
            mark();
            leave();
            assert_eq!(depth(), 0);
            assert_eq!(defer(libc::SIGUSR1), 0, "a stale mark is no hold");
            enter();
            enter();
            mark();
            fault(true);
            assert_eq!(depth(), 0);
            assert_eq!(defer(libc::SIGUSR2), 0, "nor after a fault to user mode");
            assert_eq!(defer(libc::SIGINT), 0);
        })
        .join()
        .unwrap();
    }

    #[test]
    fn a_signal_deferred_before_a_fault_is_raised_by_it() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let _h = IntHandler::new();
        std::thread::spawn(|| {
            let base = HANDLED.load(Ordering::SeqCst);
            mark();
            enter();
            raise_int();
            assert_eq!(HANDLED.load(Ordering::SeqCst), base);
            fault(false);
            assert_eq!(HANDLED.load(Ordering::SeqCst), base + 1);
            assert_eq!(depth(), 0);
        })
        .join()
        .unwrap();
    }

    #[test]
    fn a_signal_in_a_hold_is_handled_once_after_the_outermost_leave() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let _h = IntHandler::new();
        std::thread::spawn(|| {
            let base = HANDLED.load(Ordering::SeqCst);
            raise_int();
            assert_eq!(HANDLED.load(Ordering::SeqCst), base + 1, "outside: at once");
            enter();
            raise_int();
            enter();
            raise_int();
            assert_eq!(HANDLED.load(Ordering::SeqCst), base + 1, "inside: deferred");
            leave();
            assert_eq!(
                HANDLED.load(Ordering::SeqCst),
                base + 1,
                "an inner leave raises nothing"
            );
            leave();
            assert_eq!(
                HANDLED.load(Ordering::SeqCst),
                base + 2,
                "raised again once at the outermost leave (two coalesce)"
            );
            enter();
            leave();
            assert_eq!(
                HANDLED.load(Ordering::SeqCst),
                base + 2,
                "nothing is left pending"
            );
        })
        .join()
        .unwrap();
    }

    /// Another thread signals a thread that does nothing but enter and leave, so signals often
    /// land inside `leave`: each is handled at once or after the leave, never lost.
    #[test]
    fn a_signal_while_leaving_is_never_lost() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let _h = IntHandler::new();
        static STOP: AtomicBool = AtomicBool::new(false);
        STOP.store(false, Ordering::SeqCst);
        let (tx, rx) = std::sync::mpsc::channel::<usize>();
        let t = std::thread::spawn(move || {
            // SAFETY: plain libc call.
            tx.send(unsafe { libc::pthread_self() } as usize).unwrap();
            while !STOP.load(Ordering::Relaxed) {
                enter();
                enter();
                leave();
                leave();
            }
            depth()
        });
        let pt = rx.recv().unwrap() as libc::pthread_t;
        let (mut lost, mut sent) = (0u32, 0u32);
        let start = Instant::now();
        while sent < 100_000 && lost < 3 && start.elapsed() < Duration::from_secs(20) {
            let before = HANDLED.load(Ordering::SeqCst);
            // SAFETY: the looping thread is alive until STOP.
            unsafe { libc::pthread_kill(pt, libc::SIGINT) };
            sent += 1;
            let deadline = Instant::now() + Duration::from_millis(500);
            while HANDLED.load(Ordering::SeqCst) == before {
                if Instant::now() > deadline {
                    lost += 1;
                    break;
                }
                std::hint::spin_loop();
            }
        }
        STOP.store(true, Ordering::SeqCst);
        assert_eq!(t.join().unwrap(), 0, "the loop ends outside any hold");
        assert_eq!(
            lost, 0,
            "{lost} of {sent} signals lost while leaving a hold"
        );
        assert!(sent >= 1000, "only {sent} signals in 20 s");
    }
}

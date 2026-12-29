//! The emulator's float-trap handler (jit/fault.rs `try_fp_trap`, for MXCSR.FTZ alone) claims
//! only its own traps: an input-denormal trap (ESR ISS.TFV|IDF) in generated code, or under
//! exactly the FPCR.IDE enable it sets on a thread running guest code with MXCSR.FTZ alone.
//! Every other native trap (code unmasking exceptions with _controlfp, Wine, the app) reaches
//! the handler installed before it (review 2026-10-31). Its own process: the test's handler
//! must be installed before the emulator's.
//!
//! macOS only: it reads Darwin's signal context, and Linux hosts (qemu-user, Neoverse) do not
//! trap float exceptions.
#![cfg(target_os = "macos")]

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

static PREV: AtomicU64 = AtomicU64::new(0);
static PREV_ESR: AtomicU32 = AtomicU32::new(0);

const FZ: u64 = 1 << 24;
const IDE: u64 = 1 << 15;
const DZE: u64 = 1 << 9;

extern "C" fn prev_handler(_sig: libc::c_int, _info: *mut libc::siginfo_t, ctx: *mut libc::c_void) {
    // SAFETY: the kernel's ucontext for this thread.
    unsafe {
        let mc = (*(ctx as *mut libc::ucontext_t)).uc_mcontext;
        PREV_ESR.store((*mc).__es.__esr, Ordering::Relaxed);
        // every trap enable off: the operation runs again and completes
        (*mc).__ns.__fpcr &= !0x9f00;
    }
    PREV.fetch_add(1, Ordering::Relaxed);
}

/// `a op b` (fdiv, or fadd for `add`) under `fpcr`, FPCR 0 after.
fn op(fpcr: u64, add: bool, a: f64, b: f64) -> f64 {
    let r: f64;
    // SAFETY: FPCR changed and restored inside the block; a trap is handled and resumed.
    unsafe {
        if add {
            std::arch::asm!("msr fpcr, {c}", "isb", "fadd {r:d}, {a:d}, {b:d}", "msr fpcr, xzr",
                c = in(reg) fpcr, a = in(vreg) a, b = in(vreg) b, r = lateout(vreg) r);
        } else {
            std::arch::asm!("msr fpcr, {c}", "isb", "fdiv {r:d}, {a:d}, {b:d}", "msr fpcr, xzr",
                c = in(reg) fpcr, a = in(vreg) a, b = in(vreg) b, r = lateout(vreg) r);
        }
    }
    r
}

fn fpcr_sticks(v: u64) -> bool {
    let got: u64;
    // SAFETY: FPCR written and read back, then the default.
    unsafe {
        std::arch::asm!("msr fpcr, {v}", "mrs {g}, fpcr", "msr fpcr, xzr", v = in(reg) v, g = lateout(reg) got);
    }
    got & v == v
}

#[test]
fn native_float_traps_reach_the_previous_handler() {
    if !fpcr_sticks(DZE | IDE | FZ) {
        eprintln!("fp_trap_chain: this CPU has no float trap enables; skipped");
        return;
    }
    // SAFETY: plain sigaction setup for SIGILL/SIGFPE.
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = prev_handler as *const () as usize;
        sa.sa_flags = libc::SA_SIGINFO;
        libc::sigemptyset(&mut sa.sa_mask);
        assert_eq!(libc::sigaction(libc::SIGILL, &sa, std::ptr::null_mut()), 0);
        assert_eq!(libc::sigaction(libc::SIGFPE, &sa, std::ptr::null_mut()), 0);
    }
    vmmate_x86::jit::fault::install_fp();
    let host = || vmmate_x86::jit::fault::FP_TRAPS_HOST.load(Ordering::Relaxed);
    let den = f64::from_bits(1);

    // a native divide by zero with FPCR.DZE: not ours, the previous handler's
    let h0 = host();
    let r = op(DZE, false, 1.0, 0.0);
    assert_eq!(r, f64::INFINITY);
    assert_eq!(
        PREV.load(Ordering::Relaxed),
        1,
        "divide-by-zero trap chained"
    );
    let esr = PREV_ESR.load(Ordering::Relaxed);
    assert_eq!(esr >> 26, 0x2c, "a trapped float exception (esr {esr:#x})");
    assert_eq!(host(), h0, "not claimed");

    // an input denormal under FZ|IDE|DZE (enables not only IDE): chained too
    let r = op(FZ | IDE | DZE, true, den, 1.0);
    assert_eq!(r, 1.0);
    assert_eq!(
        PREV.load(Ordering::Relaxed),
        2,
        "IDE|DZE denormal trap chained"
    );
    assert_eq!(host(), h0);

    // an input denormal under exactly FZ|IDE on a native thread (no guest code, so not armed
    // by the emulator: its own _controlfp unmasking): chained too
    let r = op(FZ | IDE, true, den, 1.0);
    assert_eq!(r, 1.0);
    assert_eq!(
        PREV.load(Ordering::Relaxed),
        3,
        "native IDE-only trap chained"
    );
    assert_eq!(host(), h0, "not claimed");
}

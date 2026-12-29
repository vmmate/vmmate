//! Every emulator thread runs its signal handlers on an alternate signal stack of at least
//! `jit::ALT_STACK_MIN` bytes (`jit::make_signals_ready` maps one, with a guard page, when the
//! thread has none or a smaller one), and the write-fault SMC drop fits in it with half of it
//! to spare. std's own stack is 16 KiB on Linux, and a debug build's drop alone used 16,128
//! bytes of it. On macOS std's threads already have SIGSTKSZ (128 KiB), which is kept.
//!
//! Its own test binary: smc, the fault handler and the alternate stacks are process-wide or
//! per-thread state the other tests would disturb.

#[path = "flags_ahead/common.rs"]
mod common;

use common::*;
use std::sync::atomic::Ordering;
use vmmate_x86::Exit;
use vmmate_x86::jit::{self, ALT_STACK_MIN, Config, fault, smc};

/// One at a time: the drop test paints the test thread's stack, the thread test checks
/// addresses that another test's mapping could take.
static TURN: std::sync::Mutex<()> = std::sync::Mutex::new(());

const PAINT: u8 = 0xa5;

fn current() -> libc::stack_t {
    // SAFETY: a query of this thread's alternate signal stack.
    unsafe {
        let mut s: libc::stack_t = std::mem::zeroed();
        assert_eq!(libc::sigaltstack(std::ptr::null(), &mut s), 0);
        s
    }
}

fn enabled(s: &libc::stack_t) -> bool {
    s.ss_flags & libc::SS_DISABLE == 0
}

/// Is `[lo, lo + len)` mapped (msync fails with ENOMEM on an unmapped range)?
fn mapped(lo: usize, len: usize) -> bool {
    // SAFETY: msync only reports on the range; MS_ASYNC writes nothing back.
    unsafe { libc::msync(lo as *mut libc::c_void, len, libc::MS_ASYNC) == 0 }
}

/// The mapping just below `lo` is a no-access guard page (/proc/self/maps).
#[cfg(target_os = "linux")]
fn guarded_below(lo: usize) -> bool {
    let maps = std::fs::read_to_string("/proc/self/maps").unwrap();
    maps.lines().any(|l| {
        let mut f = l.split_whitespace();
        let range = f.next().unwrap_or("");
        let perms = f.next().unwrap_or("");
        range
            .split_once('-')
            .and_then(|(_, end)| usize::from_str_radix(end, 16).ok())
            == Some(lo)
            && perms.starts_with("---")
    })
}

#[test]
fn the_write_fault_drop_fits_the_alt_stack_with_headroom() {
    let _t = TURN.lock().unwrap_or_else(|e| e.into_inner());
    smc::enable();
    fault::install_guest_faults();
    let mut c = Case::new(SRC, Config::default(), None);
    // translates the caller, whose look-ahead write-protects the target's page
    let (e, _) = c.go(5, 5);
    assert_eq!(e, Exit::Boundary(c.end));
    let s = current();
    assert!(
        enabled(&s) && s.ss_size >= ALT_STACK_MIN,
        "a ready thread's alternate stack: flags {:#x}, {} bytes (want at least {ALT_STACK_MIN})",
        s.ss_flags,
        s.ss_size
    );
    if cfg!(target_os = "linux") {
        assert!(
            jit::alt_stack().is_some(),
            "std's 16 KiB stack was not replaced"
        );
    }
    if let Some((lo, size)) = jit::alt_stack() {
        assert_eq!((lo, size), (s.ss_sp as usize, s.ss_size));
        #[cfg(target_os = "linux")]
        assert!(guarded_below(lo), "no guard page below {lo:#x}");
    }
    let lo = s.ss_sp.cast::<u8>();
    // SAFETY: this thread's alternate stack, not in use outside a handler (none runs here)
    unsafe { std::ptr::write_bytes(lo, PAINT, s.ss_size) };
    let faults = smc::WRITE_FAULTS.load(Ordering::Relaxed);
    // the target's own bytes written back: a write fault that drops the caller
    store(c.target, &bytes_at(c.target, 3));
    assert!(
        smc::WRITE_FAULTS.load(Ordering::Relaxed) > faults,
        "the write took no fault: {}",
        smc::audit(c.target)
    );
    // SAFETY: as above; the handler has returned
    let low = (0..s.ss_size).find(|&i| unsafe { *lo.add(i) } != PAINT);
    let used = low.map_or(0, |i| s.ss_size - i);
    eprintln!(
        "write-fault SMC drop: {used} of {} alternate-stack bytes",
        s.ss_size
    );
    assert!(used > 0, "the handler did not run on the alternate stack");
    assert!(
        used * 2 <= ALT_STACK_MIN,
        "the drop used {used} bytes: more than half of the {ALT_STACK_MIN}-byte minimum"
    );
    let (e, _) = c.go(5, 5);
    assert_eq!(e, Exit::Boundary(c.end));
}

#[test]
fn every_ready_thread_gets_one_and_its_exit_unmaps_it() {
    let _t = TURN.lock().unwrap_or_else(|e| e.into_inner());
    for _ in 0..32 {
        let ours = std::thread::spawn(|| {
            jit::make_signals_ready(|| {});
            let s = current();
            assert!(enabled(&s) && s.ss_size >= ALT_STACK_MIN);
            jit::alt_stack()
        })
        .join()
        .unwrap();
        if cfg!(target_os = "linux") {
            assert!(ours.is_some(), "std's 16 KiB stack was not replaced");
        }
        if let Some((lo, size)) = ours {
            assert!(
                !mapped(lo, size),
                "the exited thread's stack at {lo:#x} is still mapped"
            );
        }
    }
}

/// Wine's own signal stack (the TEB block's 64 KiB + 0x3800, 0xc800 bytes) stays: Wine's fault
/// code tells a nested fault by that range.
#[test]
fn wines_signal_stack_is_kept() {
    let _t = TURN.lock().unwrap_or_else(|e| e.into_inner());
    std::thread::spawn(|| {
        // SAFETY: a mapping of our own, made this thread's alternate stack, turned off and
        // unmapped before the thread ends
        unsafe {
            let len = 0x2_0000;
            let p = libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            );
            assert_ne!(p, libc::MAP_FAILED);
            let block = (p as usize + 0xffff) & !0xffff;
            let wine = libc::stack_t {
                ss_sp: (block + 0x3800) as *mut libc::c_void,
                ss_flags: 0,
                ss_size: 0x1_0000 - 0x3800,
            };
            assert_eq!(libc::sigaltstack(&wine, std::ptr::null_mut()), 0);
            jit::make_signals_ready(|| {});
            let s = current();
            assert_eq!(
                (s.ss_sp as usize, s.ss_size, jit::alt_stack()),
                (block + 0x3800, 0x1_0000 - 0x3800, None)
            );
            let off = libc::stack_t {
                ss_sp: std::ptr::null_mut(),
                ss_flags: libc::SS_DISABLE,
                ss_size: ALT_STACK_MIN,
            };
            assert_eq!(libc::sigaltstack(&off, std::ptr::null_mut()), 0);
            libc::munmap(p, len);
        }
    })
    .join()
    .unwrap();
}

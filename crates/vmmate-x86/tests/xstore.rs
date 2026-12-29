//! The fault-safe store into guest memory (jit::xcopy::store, ndll's slot-1 `copy_out`): a write
//! to unmapped or read-only memory fails the store instead of crashing (with the guest-fault
//! handlers installed, as in the emulator DLLs). Its own test binary: installing the handlers
//! is process-wide. Run it under scripts/nocrash.sh (it faults on purpose).

use std::sync::atomic::Ordering;
use vmmate_x86::jit::{fault, xcopy};

fn map(prot: libc::c_int) -> u64 {
    // SAFETY: a fresh anonymous mapping of our own.
    let p = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            0x8000,
            prot,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    };
    assert!(p != libc::MAP_FAILED);
    p as u64
}

#[test]
fn store_to_unwritable_memory_fails() {
    fault::install_guest_faults();
    let (none, ro, ok) = (
        map(libc::PROT_NONE),
        map(libc::PROT_READ),
        map(libc::PROT_READ | libc::PROT_WRITE),
    );
    let before = xcopy::RECOVERED_STORES.load(Ordering::Relaxed);
    assert!(!xcopy::store(none + 0x100, &[1; 16]));
    assert!(!xcopy::store(ro, &[1; 3]));
    // SAFETY: our mapping.
    assert_eq!(unsafe { *(ro as *const u8) }, 0);
    // writable up to the end of a (16 KiB) page, then a read-only one
    // SAFETY: our mapping.
    unsafe { libc::mprotect((ok + 0x4000) as *mut libc::c_void, 0x4000, libc::PROT_READ) };
    assert!(xcopy::store(ok + 0x4000 - 16, &[0xcd; 16]));
    // SAFETY: our mapping.
    assert_eq!(unsafe { *((ok + 0x4000 - 1) as *const u8) }, 0xcd);
    assert!(!xcopy::store(ok + 0x4000 - 8, &[0xee; 16]));
    assert_eq!(xcopy::RECOVERED_STORES.load(Ordering::Relaxed) - before, 3);
    // stores work again afterwards
    assert!(xcopy::store(ok, &[7, 8]));
    // SAFETY: our mapping.
    assert_eq!(unsafe { *((ok + 1) as *const u8) }, 8);
}

#[test]
fn step_exits_are_found_once_added() {
    use vmmate_x86::jit::native;
    assert!(!native::is_step_exit(0x7000_1000));
    assert!(native::add_step_exit(0x7000_1000));
    assert!(native::add_step_exit(0x7000_1000));
    assert!(native::add_step_exit(0x7000_2000));
    assert!(native::is_step_exit(0x7000_1000) && native::is_step_exit(0x7000_2000));
    assert!(!native::is_step_exit(0x7000_3000));
    assert!(!native::add_step_exit(0));
}

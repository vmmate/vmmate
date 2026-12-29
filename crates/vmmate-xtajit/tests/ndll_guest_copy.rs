//! ndll's fault-safe guest copies, a slot-1 provider's only access to guest memory:
//! a guest page that faults turns into an error the caller's Rust unwinds normally,
//! so a lock it holds is released, instead of T1's landing pad skipping its frames. Its own test
//! binary (the guest-fault handlers are process-wide). Run it under scripts/nocrash.sh: it
//! faults on purpose.

use std::sync::Mutex;

use vmmate_x86::jit::fault;
use vmmate_xtajit::ndll::{GuestFault, guest_copy_in, guest_copy_out};

const END: u64 = u64::MAX;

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
fn a_faulting_copy_returns_an_error_and_the_held_lock_is_released() {
    fault::install_guest_faults();
    let (none, ro, rw) = (
        map(libc::PROT_NONE),
        map(libc::PROT_READ),
        map(libc::PROT_READ | libc::PROT_WRITE),
    );
    // rw: one writable 16 KiB page, then an unmapped one
    // SAFETY: our mapping.
    unsafe {
        std::ptr::write_bytes(rw as *mut u8, 0x5a, 0x4000);
        libc::munmap((rw + 0x4000) as *mut libc::c_void, 0x4000);
    }
    let state = Mutex::new(0u32);
    // a provider-shaped call: the device lock taken, the guest's argument copied in, the state
    // changed only after the last fallible read
    let call = |src: u64| -> Result<u32, GuestFault> {
        let mut g = state.lock().unwrap();
        let mut a = [0u8; 16];
        guest_copy_in(&mut a, src, END)?;
        *g += 1;
        Ok(*g)
    };
    assert_eq!(call(none + 0x100), Err(GuestFault));
    assert!(
        state.try_lock().is_ok(),
        "the lock held across the fault was released"
    );
    assert_eq!(
        call(rw + 0x4000 - 8),
        Err(GuestFault),
        "a range into an unmapped page"
    );
    assert_eq!(*state.lock().unwrap(), 0, "nothing changed");
    assert_eq!(call(rw + 0x4000 - 16), Ok(1));

    // outputs: the same under the lock
    let put = |dst: u64| -> Result<(), GuestFault> {
        let _g = state.lock().unwrap();
        guest_copy_out(dst, &0x1122_3344u32.to_le_bytes(), END)
    };
    assert_eq!(put(ro), Err(GuestFault));
    assert_eq!(put(none), Err(GuestFault));
    assert!(state.try_lock().is_ok());
    // SAFETY: our mapping.
    assert_eq!(unsafe { *(ro as *const u32) }, 0);
    assert_eq!(put(rw + 8), Ok(()));
    // SAFETY: our mapping.
    assert_eq!(unsafe { *((rw + 8) as *const u32) }, 0x1122_3344);

    // the guest's end: a range past it fails before any access
    let mut a = [0u8; 16];
    assert_eq!(
        guest_copy_in(&mut a, (1 << 32) - 8, 1 << 32),
        Err(GuestFault)
    );
    assert_eq!(
        guest_copy_out(u64::MAX - 1, &[1, 2, 3], END),
        Err(GuestFault)
    );
    assert_eq!(guest_copy_in(&mut [], none, END), Ok(()));
}

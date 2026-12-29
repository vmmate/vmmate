//! The translator's fault-safe guest-code copy (jit::xcopy): a read of unmapped or protected
//! memory fails the copy instead of crashing (with the guest-fault handlers installed, as in
//! the emulator DLLs). Its own test binary: installing the handlers is process-wide.

use vmmate_x86::jit::{fault, xcopy};

#[test]
fn copy_of_unreadable_memory_fails() {
    fault::install_guest_faults();
    // SAFETY: fresh mappings of our own.
    let (none, ok) = unsafe {
        let none = libc::mmap(
            std::ptr::null_mut(),
            0x8000,
            libc::PROT_NONE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        );
        let ok = libc::mmap(
            std::ptr::null_mut(),
            0x8000,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        );
        assert!(none != libc::MAP_FAILED && ok != libc::MAP_FAILED);
        (none as u64, ok as u64)
    };
    let before = xcopy::RECOVERED.load(std::sync::atomic::Ordering::Relaxed);
    let mut b = [0u8; 16];
    assert!(!xcopy::copy(&mut b, none + 0x100));
    // readable memory up to the end of a (16 KiB) page, then an unmapped one
    // SAFETY: our mapping.
    unsafe {
        std::ptr::write_bytes(ok as *mut u8, 0xab, 0x4000);
        libc::munmap((ok + 0x4000) as *mut libc::c_void, 0x4000);
    }
    assert!(xcopy::copy(&mut b, ok + 0x4000 - 16));
    assert_eq!(b, [0xab; 16]);
    assert!(!xcopy::copy(&mut b, ok + 0x4000 - 8));
    assert_eq!(&b[..8], &[0xab; 8]);
    assert!(xcopy::read::<4>(none).is_none());
    assert_eq!(
        xcopy::RECOVERED.load(std::sync::atomic::Ordering::Relaxed) - before,
        3
    );
    // the copy works again afterwards
    assert_eq!(xcopy::read::<2>(ok), Some([0xab, 0xab]));
}

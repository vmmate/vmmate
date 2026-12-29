//! GPU probe for the executor's op 15 failure (docs/designs/startup-compile.md, item 4):
//! `newBufferWithBytesNoCopy(114688) failed` after a Unity asset unload, right after the first
//! timed-out fence wait. Lead hypothesis: Metal refuses a no-copy buffer over an address range
//! that an earlier no-copy buffer, still alive, covered before the range was unmapped and mapped
//! again. This records what Metal does in three cases (a fresh range, the same address remapped
//! under the live buffer, the same address once that buffer is gone) and fails only if the
//! control is refused; the Mac pass reads the printed lines.
#![cfg(target_os = "macos")]

use vmmate_metal::{Device, Pool};

/// The failing size (7 x 16 KiB pages).
const LEN: usize = 114_688;

/// An anonymous read-write mapping of [`LEN`] bytes (with `fixed`: replacing this test's own
/// mapping at `at`, which gets fresh pages).
fn map(at: *mut u8, fixed: bool) -> *mut u8 {
    let flags = libc::MAP_ANON | libc::MAP_PRIVATE | if fixed { libc::MAP_FIXED } else { 0 };
    // SAFETY: an anonymous mapping; with MAP_FIXED, `at..at + LEN` is a range this test mapped
    // itself, which no Rust reference points into.
    let p = unsafe {
        libc::mmap(
            at.cast(),
            LEN,
            libc::PROT_READ | libc::PROT_WRITE,
            flags,
            -1,
            0,
        )
    };
    assert_ne!(p, libc::MAP_FAILED, "mmap");
    p.cast()
}

fn said<T>(r: &Result<T, String>) -> String {
    match r {
        Ok(_) => "accepted".into(),
        Err(e) => format!("refused ({e})"),
    }
}

#[test]
fn probe_no_copy_over_a_range_remapped_under_a_live_buffer() {
    vmmate_gpulock::gpu_test_guard!();
    let _pool = Pool::new();
    let dev = Device::system_default().unwrap();
    let p = map(std::ptr::null_mut(), false);
    // SAFETY: page-aligned (mmap), LEN a multiple of the 16 KiB page, mapped read-write. No
    // command buffer ever uses these buffers, so the GPU never reads the range after it goes.
    let first = unsafe { dev.new_buffer_no_copy(p, LEN) };
    assert!(first.is_ok(), "the first no-copy buffer: {}", said(&first));
    let q = map(std::ptr::null_mut(), false);
    // SAFETY: as above, a second range of its own.
    let control = unsafe { dev.new_buffer_no_copy(q, LEN) };
    // the range is replaced in one step (MAP_FIXED over the live mapping, no munmap gap in which
    // another thread's mapping could land and then be overwritten)
    let again = map(p, true);
    assert_eq!(again, p, "MAP_FIXED gives the same address back");
    // SAFETY: as above (the range is mapped again, read-write).
    let remapped = unsafe { dev.new_buffer_no_copy(again, LEN) };
    drop(first);
    // SAFETY: as above.
    let after = unsafe { dev.new_buffer_no_copy(again, LEN) };
    eprintln!(
        "op 15 probe ({LEN} bytes): another address {}; the same address remapped under the live \
         buffer {}; the same address once that buffer is gone {}",
        said(&control),
        said(&remapped),
        said(&after),
    );
    let control_accepted = control.is_ok();
    drop((control, remapped, after));
    // SAFETY: both ranges are this test's own; every buffer over them is gone.
    unsafe {
        libc::munmap(again.cast(), LEN);
        libc::munmap(q.cast(), LEN);
    }
    assert!(control_accepted, "a fresh range must be accepted");
}

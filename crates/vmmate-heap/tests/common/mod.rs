// A Linux/macOS OS layer for the crate's tests and the bench: mmap reservations aligned to 64 KiB,
// mprotect commits, futex (Linux) or spin-yield waits, a thread-local cache slot whose destructor
// runs the heap's thread detach.
#![allow(dead_code, reason = "each test binary uses a subset")]

use std::cell::Cell;
use std::sync::Once;

use vmmate_heap::os::Os;

const GRAN: usize = 0x10000;

unsafe extern "C" fn reserve(size: usize, _exec: i32) -> *mut u8 {
    // SAFETY: anonymous mappings only. Round the virtual reservation to GRAN (64 KiB, matching
    // Windows NtAllocateVirtualMemory) so two <64 KiB fixed heaps never share a radix granule.
    unsafe {
        let map_size = (size + GRAN - 1) & !(GRAN - 1);
        let len = map_size + GRAN;
        let p = libc::mmap(
            std::ptr::null_mut(),
            len,
            libc::PROT_NONE,
            libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE,
            -1,
            0,
        );
        if p == libc::MAP_FAILED {
            return std::ptr::null_mut();
        }
        let a = p as usize;
        let aligned = (a + GRAN - 1) & !(GRAN - 1);
        if aligned > a {
            libc::munmap(p, aligned - a);
        }
        let end = a + len;
        if end > aligned + map_size {
            libc::munmap(
                (aligned + map_size) as *mut libc::c_void,
                end - aligned - map_size,
            );
        }
        aligned as *mut u8
    }
}

unsafe extern "C" fn commit(addr: *mut u8, size: usize, exec: i32) -> i32 {
    let prot = libc::PROT_READ | libc::PROT_WRITE | if exec != 0 { libc::PROT_EXEC } else { 0 };
    // SAFETY: the heap passes ranges of its reservations.
    i32::from(unsafe { libc::mprotect(addr.cast(), size, prot) } == 0)
}

unsafe extern "C" fn decommit(addr: *mut u8, size: usize) {
    // SAFETY: as above.
    unsafe {
        libc::madvise(addr.cast(), size, libc::MADV_DONTNEED);
        libc::mprotect(addr.cast(), size, libc::PROT_NONE);
    }
}

/// Unmap released ranges even on 64-bit hosts: long runs (the fuzz target) would otherwise pile up
/// mappings, and under ASan the shadow memory of every fresh address range.
pub static UNMAP_ON_RELEASE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// On 64-bit hosts a released range stays reserved (no access, no memory) unless
/// [`UNMAP_ON_RELEASE`]: tests run in parallel and check stale handles and pointers, which a reused
/// address would make flaky.
unsafe extern "C" fn release(addr: *mut u8, size: usize) {
    // SAFETY: a whole reservation of ours (rounded to GRAN as in `reserve`).
    unsafe {
        let map_size = (size + GRAN - 1) & !(GRAN - 1);
        if cfg!(target_pointer_width = "64")
            && !UNMAP_ON_RELEASE.load(std::sync::atomic::Ordering::Relaxed)
        {
            libc::mmap(
                addr.cast(),
                map_size,
                libc::PROT_NONE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_FIXED | libc::MAP_NORESERVE,
                -1,
                0,
            );
        } else {
            libc::munmap(addr.cast(), map_size);
        }
    }
}

#[cfg(target_os = "linux")]
unsafe extern "C" fn thread_id() -> u32 {
    // SAFETY: no preconditions.
    unsafe { libc::gettid() as u32 }
}

#[cfg(target_os = "macos")]
unsafe extern "C" fn thread_id() -> u32 {
    let mut id = 0u64;
    // SAFETY: the calling thread, an out-pointer to a live u64.
    unsafe { libc::pthread_threadid_np(0, &mut id) };
    id as u32
}

/// Milliseconds every wait sleeps before it blocks: widens the window in which a wake lands before
/// the waiter sleeps and is lost, as a preemption there would.
pub static WAIT_DELAY_MS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

#[cfg(target_os = "linux")]
unsafe extern "C" fn wait(addr: *const u32, expected: u32, timeout_ms: u32) {
    let delay = WAIT_DELAY_MS.load(std::sync::atomic::Ordering::Relaxed);
    if delay != 0 {
        std::thread::sleep(std::time::Duration::from_millis(delay.into()));
    }
    let ts = libc::timespec {
        tv_sec: (timeout_ms / 1000) as _,
        tv_nsec: ((timeout_ms % 1000) * 1_000_000) as _,
    };
    let tp = if timeout_ms == vmmate_heap::os::FOREVER {
        std::ptr::null()
    } else {
        &ts as *const libc::timespec
    };
    // SAFETY: a futex wait on a live word.
    unsafe {
        libc::syscall(
            libc::SYS_futex,
            addr,
            libc::FUTEX_WAIT | libc::FUTEX_PRIVATE_FLAG,
            expected,
            tp,
        )
    };
}

#[cfg(target_os = "linux")]
fn futex_wake(addr: *const u32, n: i32) {
    // SAFETY: as above.
    unsafe {
        libc::syscall(
            libc::SYS_futex,
            addr,
            libc::FUTEX_WAKE | libc::FUTEX_PRIVATE_FLAG,
            n,
        )
    };
}

#[cfg(target_os = "linux")]
unsafe extern "C" fn wake(addr: *const u32) {
    futex_wake(addr, i32::MAX);
}

#[cfg(target_os = "linux")]
unsafe extern "C" fn wake_one(addr: *const u32) {
    futex_wake(addr, 1);
}

#[cfg(not(target_os = "linux"))]
unsafe extern "C" fn wait(addr: *const u32, expected: u32, _timeout_ms: u32) {
    // SAFETY: a live word.
    if unsafe { std::ptr::read_volatile(addr) } == expected {
        std::thread::yield_now();
    }
}

#[cfg(not(target_os = "linux"))]
unsafe extern "C" fn wake(_addr: *const u32) {}

#[cfg(not(target_os = "linux"))]
unsafe extern "C" fn wake_one(_addr: *const u32) {}

thread_local! {
    static SLOT: Cell<*mut u8> = const { Cell::new(std::ptr::null_mut()) };
    static DETACH: Detach = const { Detach };
}

struct Detach;

impl Drop for Detach {
    fn drop(&mut self) {
        vmmate_heap::tcache::thread_detach();
    }
}

unsafe extern "C" fn tls() -> *mut *mut u8 {
    let _ = DETACH.try_with(|_| ());
    SLOT.with(|s| s.as_ptr())
}

static OS4K: Os = Os {
    reserve,
    commit,
    decommit,
    release,
    thread_id,
    wait,
    wake,
    wake_one,
    tls,
    page_size: 4096,
};
static OS16K: Os = Os {
    reserve,
    commit,
    decommit,
    release,
    thread_id,
    wait,
    wake,
    wake_one,
    tls,
    page_size: 16384,
};
static INIT: Once = Once::new();
static mut PROCESS: usize = 0;

/// Install the OS layer (host 4 KiB pages, or 16 KiB commit granularity as on Apple Silicon) and
/// create the process heap (the first heap). Returns the process heap.
pub fn init_with(page16k: bool) -> *mut u8 {
    INIT.call_once(|| {
        assert!(vmmate_heap::os::init(if page16k { &OS16K } else { &OS4K }));
        let h =
            vmmate_heap::heap::create(vmmate_heap::HEAP_GROWABLE, std::ptr::null_mut(), 0, 0, 0);
        assert!(!h.is_null());
        // SAFETY: written once under the Once.
        unsafe { PROCESS = h as usize };
    });
    // SAFETY: written once before any read (Once).
    unsafe { PROCESS as *mut u8 }
}

pub fn init() -> *mut u8 {
    // SAFETY: no preconditions.
    let host16k = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } > 4096;
    init_with(host16k || std::env::var_os("VMMATE_HEAP_TEST_16K").is_some())
}

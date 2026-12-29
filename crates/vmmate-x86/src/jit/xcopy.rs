//! Fault-safe reads of guest code: translation copies the guest bytes it decodes through one
//! small assembly routine whose faults the signal handlers recognise by PC ([`recover`]) and
//! turn into a failed copy, instead of a host crash or a fault reported as the guest's. Guest
//! memory can go away under a translation (another thread unmapping it; once translation runs
//! outside the translation lock, also while the unmap's notification waits for nothing), and
//! the copy is where the translator learns it.
//!
//! The callers still probe readability first (`code_avail`): a guard page must never be touched.

// The routine's labels: Mach-O symbols take a leading underscore and .private_extern, ELF ones
// neither and .hidden (the Linux build is the test harness).
#[cfg(target_arch = "aarch64")]
macro_rules! xcopy_asm {
    ($p:literal, $vis:literal, $n:literal, $guest:literal) => {
        std::arch::global_asm!(
            ".text",
            ".p2align 2",
            concat!(".globl ", $p, $n, ""),
            concat!($vis, " ", $p, $n, ""),
            concat!($p, $n, ":"),
            concat!(".globl ", $p, $n, "_start"),
            concat!($vis, " ", $p, $n, "_start"),
            concat!($p, $n, "_start:"),
            // no guest access spans two 4 KiB pages (MP107-REG): bytes until the guest side
            // ($guest) is 8-byte aligned, then aligned words, then the tail in bytes. Thunderbird's
            // translator sat at 99 % CPU on an unaligned word load crossing from one guest
            // mapping into the next (SPINWAIT's scan, translation lock held); whether that load
            // faulted in a loop or never completed is not proven, so no access makes the crossing
            "cbz x2, 2f",
            "6:",
            concat!("tst ", $guest, ", #7"),
            "b.eq 4f",
            "ldrb w9, [x1], #1",
            "strb w9, [x0], #1",
            "subs x2, x2, #1",
            "b.ne 6b",
            "b 2f",
            "4:",
            "cmp x2, #8",
            "b.lo 3f",
            "ldr x9, [x1], #8",
            "str x9, [x0], #8",
            "sub x2, x2, #8",
            "b 4b",
            // the tail: bytes
            "3:",
            "cbz x2, 2f",
            "1:",
            "ldrb w9, [x1], #1",
            "strb w9, [x0], #1",
            "subs x2, x2, #1",
            "b.ne 1b",
            "2:",
            "mov x0, #1",
            "ret",
            concat!(".globl ", $p, $n, "_end"),
            concat!($vis, " ", $p, $n, "_end"),
            concat!($p, $n, "_end:"),
            concat!(".globl ", $p, $n, "_fail"),
            concat!($vis, " ", $p, $n, "_fail"),
            concat!($p, $n, "_fail:"),
            "mov x0, #0",
            "ret",
        );
    };
}

#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
xcopy_asm!("_", ".private_extern", "vmm_xcopy", "x1");
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
xcopy_asm!("_", ".private_extern", "vmm_xstore", "x0");
#[cfg(all(target_arch = "aarch64", not(target_os = "macos")))]
xcopy_asm!("", ".hidden", "vmm_xcopy", "x1");
#[cfg(all(target_arch = "aarch64", not(target_os = "macos")))]
xcopy_asm!("", ".hidden", "vmm_xstore", "x0");

// SPIN-PARK: arm the exclusive monitor on a guest byte and wait for an event unless
// the byte no longer holds the value given (Linux arm64's __cmpwait). Another core's write to the
// byte's reservation granule, the OS's event stream (macOS: about every 1.3 us on the M2) or an
// interrupt ends the wait. `sevl; wfe` first clears an event left over, so the last `wfe` waits;
// `clrex` drops the reservation, so no later store-exclusive can pair with it.
// A fault of the load (its one instruction is the start..end range) resumes at the failure return.
#[cfg(target_arch = "aarch64")]
macro_rules! xwatch_asm {
    ($p:literal, $vis:literal) => {
        std::arch::global_asm!(
            ".text",
            ".p2align 2",
            concat!(".globl ", $p, "vmm_xwatch"),
            concat!($vis, " ", $p, "vmm_xwatch"),
            concat!($p, "vmm_xwatch:"),
            "sevl",
            "wfe",
            concat!(".globl ", $p, "vmm_xwatch_start"),
            concat!($vis, " ", $p, "vmm_xwatch_start"),
            concat!($p, "vmm_xwatch_start:"),
            "ldxrb w9, [x0]",
            concat!(".globl ", $p, "vmm_xwatch_end"),
            concat!($vis, " ", $p, "vmm_xwatch_end"),
            concat!($p, "vmm_xwatch_end:"),
            "cmp w9, w1, uxtb",
            "b.ne 1f",
            "wfe",
            "1:",
            "clrex",
            "mov x0, #1",
            "ret",
            concat!(".globl ", $p, "vmm_xwatch_fail"),
            concat!($vis, " ", $p, "vmm_xwatch_fail"),
            concat!($p, "vmm_xwatch_fail:"),
            "mov x0, #0",
            "ret",
        );
    };
}

#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
xwatch_asm!("_", ".private_extern");
#[cfg(all(target_arch = "aarch64", not(target_os = "macos")))]
xwatch_asm!("", ".hidden");

#[cfg(target_arch = "aarch64")]
unsafe extern "C" {
    /// Wait for an event with the monitor armed on the byte at `at`, unless it no longer holds
    /// `expect` (its low byte); 1, or 0 when the load faulted (resumed at `vmm_xwatch_fail`).
    fn vmm_xwatch(at: *const u8, expect: u32) -> u64;
    static vmm_xwatch_start: u8;
    static vmm_xwatch_end: u8;
    fn vmm_xwatch_fail();
}

/// SPIN-PARK: wait in WFE until the guest byte at `at` may have changed from `expect` (a write to
/// its cache line, or the event stream's next tick); false when it is not readable. Elsewhere a
/// spin-loop hint.
pub fn watch(at: u64, expect: u8) -> bool {
    #[cfg(target_arch = "aarch64")]
    // SAFETY: reads only the byte at `at`; a fault ends the call (recover).
    let ok = unsafe { vmm_xwatch(at as *const u8, expect as u32) != 0 };
    #[cfg(not(target_arch = "aarch64"))]
    let ok = {
        let _ = (at, expect);
        std::hint::spin_loop();
        true
    };
    if !ok {
        super::forget_readable(at, 1);
    }
    ok
}

#[cfg(target_arch = "aarch64")]
unsafe extern "C" {
    /// Copy `n` bytes from `src` to `dst`; 1, or 0 when a read faulted (resumed at
    /// `vmm_xcopy_fail` by the signal handler).
    fn vmm_xcopy(dst: *mut u8, src: *const u8, n: usize) -> u64;
    static vmm_xcopy_start: u8;
    static vmm_xcopy_end: u8;
    fn vmm_xcopy_fail();
    /// The same copy into guest memory (`dst` the guest's): 0 when a write faulted that the
    /// host could not resolve (resumed at `vmm_xstore_fail`, see [`recover_store`]).
    fn vmm_xstore(dst: *mut u8, src: *const u8, n: usize) -> u64;
    static vmm_xstore_start: u8;
    static vmm_xstore_end: u8;
    fn vmm_xstore_fail();
}

/// Copy `src` into guest memory at `dst`; false when part of it is not writable (a fault the
/// host did not resolve: under Wine's hook, write watches, W^X flips and stack-guard growth are
/// resolved first and the store restarts). Bytes before the faulting word may be written.
pub fn store(dst: u64, src: &[u8]) -> bool {
    if src.is_empty() {
        return true;
    }
    // SAFETY: reads only `src`; writes of `dst` that fault end the copy (recover_store).
    unsafe { vmm_xstore(dst as *mut u8, src.as_ptr(), src.len()) != 0 }
}

/// Copy guest memory at `src` into `dst`; false when part of it is not readable (a fault).
pub fn copy(dst: &mut [u8], src: u64) -> bool {
    if dst.is_empty() {
        return true;
    }
    // SAFETY: writes only `dst`; reads of `src` that fault end the copy (recover).
    let ok = unsafe { vmm_xcopy(dst.as_mut_ptr(), src as *const u8, dst.len()) != 0 };
    if !ok {
        // the readable-page cache said otherwise (a page that went away without a
        // notification that reached the emulator, or one racing it): forget it, so the next
        // `code_avail` asks the kernel instead of the translator failing the same copy again
        // and again (a thread interpreting a guest loop one instruction per lock hold, every
        // translation attempt faulting in here: Firefox on r13, emu-9)
        super::forget_readable(src, dst.len() as u64);
    }
    ok
}

/// Read `N` guest bytes at `src` (None when not readable).
pub fn read<const N: usize>(src: u64) -> Option<[u8; N]> {
    let mut b = [0u8; N];
    copy(&mut b, src).then_some(b)
}

/// A copy of guest code ahead of the decoder (up to 64 bytes, never past the page the last
/// readable byte asked for lies in): consecutive instructions decode from one copy.
pub(crate) struct Window {
    base: u64,
    len: usize,
    buf: [u8; 64],
}

impl Default for Window {
    fn default() -> Self {
        Window {
            base: 0,
            len: 0,
            buf: [0; 64],
        }
    }
}

impl Window {
    /// The longest instruction's bytes at `addr` when the last copy holds them all.
    pub fn held(&self, addr: u64) -> Option<&[u8]> {
        let o = usize::try_from(addr.checked_sub(self.base)?).ok()?;
        self.buf[..self.len].get(o..o.checked_add(crate::decode::MAX_LEN)?)
    }

    /// The `avail` guest bytes at `addr` (`avail`: readable there, as `code_avail` says; its
    /// last byte's page is readable when `avail` is the longest instruction), or None when
    /// the copy faults.
    pub fn bytes(&mut self, addr: u64, avail: usize) -> Option<&[u8]> {
        if addr < self.base || addr + avail as u64 > self.base + self.len as u64 {
            let len = if avail == crate::decode::MAX_LEN {
                let last = addr + avail as u64 - 1;
                let page_end = (last | 0xfff) + 1;
                ((page_end - addr) as usize).min(64)
            } else {
                avail
            };
            if !copy(&mut self.buf[..len], addr) {
                self.len = 0;
                return None;
            }
            self.base = addr;
            self.len = len;
        }
        let o = (addr - self.base) as usize;
        Some(&self.buf[o..o + avail])
    }
}

/// From a SIGSEGV/SIGBUS handler, first of all: a fault inside the copy routine (or [`watch`]'s
/// load) resumes at its failure return. True when it was one.
///
/// # Safety
/// `mc` is the signal's machine context for this thread.
#[cfg(target_arch = "aarch64")]
pub(crate) unsafe fn recover(mc: super::host::Mc) -> bool {
    // SAFETY: caller's contract; the symbols are our routine's labels.
    unsafe {
        let ss = super::host::ss(mc);
        let pc = (*ss).__pc;
        let (s, e) = (
            &raw const vmm_xcopy_start as u64,
            &raw const vmm_xcopy_end as u64,
        );
        let (ws, we) = (
            &raw const vmm_xwatch_start as u64,
            &raw const vmm_xwatch_end as u64,
        );
        let fail = if pc >= s && pc < e {
            vmm_xcopy_fail as *const () as u64
        } else if pc >= ws && pc < we {
            vmm_xwatch_fail as *const () as u64
        } else {
            return false;
        };
        RECOVERED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        (*ss).__pc = fail;
        true
    }
}

/// From Wine's unresolved stage (or our own handler without Wine, right after [`recover`]): a
/// fault inside [`store`] resumes at its failure return. Not at Wine's first stage, so that a
/// write watch or a guard page is resolved by Wine and the store retried, as the guest's own
/// store would be. True when it was one.
///
/// # Safety
/// `mc` is the signal's machine context for this thread.
#[cfg(target_arch = "aarch64")]
pub(crate) unsafe fn recover_store(mc: super::host::Mc) -> bool {
    // SAFETY: caller's contract; the symbols are our routine's labels.
    unsafe {
        let ss = super::host::ss(mc);
        let pc = (*ss).__pc;
        let (s, e) = (
            &raw const vmm_xstore_start as u64,
            &raw const vmm_xstore_end as u64,
        );
        if pc < s || pc >= e {
            return false;
        }
        RECOVERED_STORES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        (*ss).__pc = vmm_xstore_fail as *const () as u64;
        true
    }
}

/// Copies that faulted (statistics).
pub static RECOVERED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Stores ([`store`]) that faulted (statistics).
pub static RECOVERED_STORES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

#[cfg(test)]
pub(crate) mod tests {
    #[test]
    fn copies_readable_memory() {
        let src = *b"hello, guest code";
        let mut d = [0u8; 17];
        assert!(super::copy(&mut d, src.as_ptr() as u64));
        assert_eq!(d, src);
        assert_eq!(super::read::<5>(src.as_ptr() as u64), Some(*b"hello"));
        // every length and offset (word path, overlapping tail, byte path)
        let src: Vec<u8> = (0..64u8).collect();
        for off in 0..8 {
            for n in 0..40 {
                let mut d = vec![0xffu8; n];
                assert!(super::copy(&mut d, src.as_ptr() as u64 + off as u64));
                assert_eq!(d, &src[off..off + n], "off {off} n {n}");
            }
        }
    }

    /// A readable host page followed by an unreadable one, unmapped on drop.
    pub(crate) struct Edge {
        pub base: u64,
        pub page: usize,
    }

    impl Edge {
        pub(crate) fn new() -> Edge {
            // SAFETY: plain libc calls on a mapping of our own.
            unsafe {
                let page = libc::sysconf(libc::_SC_PAGESIZE) as usize;
                let p = libc::mmap(
                    std::ptr::null_mut(),
                    2 * page,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_PRIVATE | libc::MAP_ANON,
                    -1,
                    0,
                );
                assert_ne!(p, libc::MAP_FAILED);
                for k in 0..page {
                    *(p as *mut u8).add(k) = k as u8;
                }
                assert_eq!(libc::mprotect(p.add(page), page, libc::PROT_NONE), 0);
                Edge {
                    base: p as u64,
                    page,
                }
            }
        }

        /// The first unreadable byte.
        pub(crate) fn edge(&self) -> u64 {
            self.base + self.page as u64
        }
    }

    impl Drop for Edge {
        fn drop(&mut self) {
            // SAFETY: our own mapping.
            unsafe { libc::munmap(self.base as *mut libc::c_void, 2 * self.page) };
        }
    }

    /// MP107-REG: a copy ending at an unreadable page reads nothing past its source, and one
    /// reaching into it fails (recovered at the first guest access into the page: a byte, or a
    /// word that starts there), at every alignment and length.
    #[test]
    fn copies_stop_at_an_unreadable_page() {
        super::super::fault::install();
        assert!(super::super::fault::copies_recover());
        let e = Edge::new();
        for n in 1..40u64 {
            for back in 0..=n.min(24) {
                let src = e.edge() - back;
                let mut d = vec![0u8; n as usize];
                let ok = super::copy(&mut d, src);
                assert_eq!(ok, back == n, "n {n} back {back}");
                if ok {
                    let want: Vec<u8> = (0..n).map(|k| (src - e.base + k) as u8).collect();
                    assert_eq!(d, want, "n {n} back {back}");
                }
            }
        }
    }

    /// SPIN-PARK's watch: returns on a byte that already differs, after an event on one that
    /// does not (the event stream bounds it on macOS; another thread's write ends it sooner), and
    /// fails on an unreadable byte instead of crashing.
    #[cfg(target_arch = "aarch64")]
    #[test]
    fn watch_waits_for_an_event_and_survives_a_fault() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicU8, Ordering::*};
        use std::time::{Duration, Instant};
        super::super::fault::install();
        let b = Arc::new(AtomicU8::new(7));
        let at = b.as_ptr() as u64;
        assert!(super::watch(at, 8), "a changed byte returns at once");
        let t = Instant::now();
        for _ in 0..1_000 {
            assert!(super::watch(at, 7));
        }
        assert!(t.elapsed() < Duration::from_secs(5), "{:?}", t.elapsed());
        let w = b.clone();
        let writer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(5));
            w.store(9, Release);
        });
        while b.load(Acquire) == 7 {
            assert!(super::watch(at, 7));
        }
        writer.join().unwrap();
        let e = Edge::new();
        assert!(!super::watch(e.edge(), 0), "an unreadable byte fails");
        assert!(super::watch(e.edge() - 1, 0));
    }

    /// The store routine: into readable host memory at every alignment, and failing into a
    /// read-only page.
    #[test]
    fn stores_stop_at_a_read_only_page() {
        super::super::fault::install();
        let e = Edge::new();
        let next = (e.base + e.page as u64) as *mut libc::c_void;
        // SAFETY: our own mapping.
        let rc = unsafe { libc::mprotect(next, e.page, libc::PROT_READ) };
        assert_eq!(rc, 0);
        let src: Vec<u8> = (100..140u8).collect();
        for n in 1..40usize {
            for back in 0..=n.min(24) {
                let dst = e.edge() - back as u64;
                let ok = super::store(dst, &src[..n]);
                assert_eq!(ok, back == n, "n {n} back {back}");
                if ok {
                    // SAFETY: readable bytes of our mapping.
                    let got = unsafe { std::slice::from_raw_parts(dst as *const u8, n) };
                    assert_eq!(got, &src[..n]);
                }
            }
        }
    }
}

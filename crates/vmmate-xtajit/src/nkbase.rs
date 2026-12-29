//! N5: kernelbase's small helpers for i386 guests (docs/designs/native-dlls.md section 4):
//! thread-local storage and the last error on the 32-bit TEB, the performance counter read in
//! user space, and the interlocked singly linked lists (SLists).
//!
//! Our own code (native-dlls.md section 7). Sources:
//! - the TEB layout in Microsoft's winternl.h / the public NT_TIB and TEB definitions for
//!   32-bit Windows: `LastErrorValue` +0x34, `TlsSlots[64]` +0xe10, `TlsExpansionSlots`
//!   +0xf94 (a pointer to the thread's 1024 further slots, allocated on first use), and
//!   `LastStatusValue` +0xbf4;
//! - the Win32 API reference: `TLS_MINIMUM_AVAILABLE` (64), `TlsGetValue` ("calls
//!   SetLastError to clear a thread's last error value when it succeeds"; an index the process
//!   cannot have allocated fails with `ERROR_INVALID_PARAMETER`), `TlsSetValue` (TRUE),
//!   `SetLastError`; `QueryPerformanceCounter` (a count of the frequency
//!   `QueryPerformanceFrequency` reports, monotonic); the SList functions
//!   (`InterlockedPushEntrySList` returns the previous first entry, `InterlockedPopEntrySList`
//!   NULL on an empty list, `InterlockedFlushSList` the old chain, `QueryDepthSList` the
//!   entry count) and winnt.h's 32-bit `SLIST_HEADER`: an 8-byte aligned union of the first
//!   entry (+0), `Depth` (+4, 16 bits) and `Sequence` (+6, 16 bits), changed by one 8-byte
//!   compare-and-swap;
//! - black-box observation of the engine's x86 code (bindings off) where Windows leaves a
//!   detail open: every push, pop and flush of a non-empty list adds 1 to `Sequence`, and
//!   `Depth` and `Sequence` wrap independently at 16 bits; a pop or flush of an empty list
//!   writes nothing; `RtlQueryPerformanceCounter` returns TRUE.
//!
//! Wine's tests (kernel32:thread, kernel32:fiber,
//! ntdll:rtl) and `ndll_bench`'s TEB checks, in both modes, are the oracles.
//!
//! The emulator runs these inline (T0 intrinsics in vmmate-x86's translator, the code lane B
//! owns); [`model`] is the reference semantics those emitters implement, with the slow path
//! (`None`) going to Wine's x86 code: an invalid index (Wine's code sets the error) and an
//! expansion slot of a thread without its array (Wine's code answers or allocates it).

use std::sync::atomic::{AtomicU64, Ordering};

use crate::guest::{MIN_PTR, gp, rd32, wr32};

/// `LastErrorValue` in the 32-bit TEB.
pub const TEB_LAST_ERROR: u32 = 0x34;
/// `TlsSlots[TLS_MINIMUM_AVAILABLE]` in the 32-bit TEB.
pub const TEB_TLS_SLOTS: u32 = 0xe10;
/// `TlsExpansionSlots` (a 32-bit pointer) in the 32-bit TEB.
pub const TEB_TLS_EXPANSION: u32 = 0xf94;
/// `LastStatusValue` in the 32-bit TEB.
pub const TEB_LAST_STATUS: u32 = 0xbf4;
/// `TLS_MINIMUM_AVAILABLE`: the slots inside the TEB.
pub const TLS_MINIMUM_AVAILABLE: u32 = 64;
/// The slots of the expansion array.
pub const TLS_EXPANSION_SLOTS: u32 = 1024;

/// The reference semantics of the inline paths (`teb` = the thread's 32-bit TEB). `None`: the
/// slow path (Wine's x86 code) with nothing changed.
pub mod model {
    use super::*;

    /// The address of slot `idx`, or None (slow path).
    fn slot(teb: u32, idx: u32) -> Option<u32> {
        if idx < TLS_MINIMUM_AVAILABLE {
            return Some(teb + TEB_TLS_SLOTS + 4 * idx);
        }
        let i = idx - TLS_MINIMUM_AVAILABLE;
        if i >= TLS_EXPANSION_SLOTS {
            return None;
        }
        let exp = rd32(teb + TEB_TLS_EXPANSION);
        (exp != 0).then(|| exp + 4 * i)
    }

    /// `TlsGetValue(idx)`: the slot's value; LastErrorValue cleared.
    pub fn tls_get(teb: u32, idx: u32) -> Option<u32> {
        let v = rd32(slot(teb, idx)?);
        wr32(teb + TEB_LAST_ERROR, 0);
        Some(v)
    }

    /// `TlsSetValue(idx, v)`: TRUE; the last error untouched.
    pub fn tls_set(teb: u32, idx: u32, v: u32) -> Option<u32> {
        wr32(slot(teb, idx)?, v);
        Some(1)
    }

    /// `SetLastError(e)` / `RtlSetLastWin32Error` / `RtlRestoreLastWin32Error`.
    pub fn set_last_error(teb: u32, e: u32) {
        wr32(teb + TEB_LAST_ERROR, e);
    }

    /// `GetLastError()` / `RtlGetLastWin32Error`.
    pub fn get_last_error(teb: u32) -> u32 {
        rd32(teb + TEB_LAST_ERROR)
    }
}

// ---- the performance counter ----

/// `NTSTATUS NtQueryPerformanceCounter(LARGE_INTEGER *counter, LARGE_INTEGER *frequency)` of
/// the engine's ntdll.so (the unix side): the clock the system call reads.
pub type NtQpc = unsafe extern "C" fn(*mut i64, *mut i64) -> u32;

static NT_QPC: AtomicU64 = AtomicU64::new(0);
/// The direct clock's `numer << 32 | denom * 100` once [`set_nt_qpc`] verified it against
/// the system call (0: every read calls [`NT_QPC`]).
static DIRECT: AtomicU64 = AtomicU64::new(0);

/// The frequency Windows apps see on this engine (QueryPerformanceFrequency): the system call's
/// 100 ns ticks.
pub const QPC_FREQUENCY: i64 = 10_000_000;

unsafe extern "C" {
    fn mach_continuous_time() -> u64;
    fn mach_timebase_info(info: *mut [u32; 2]) -> i32;
}

/// Host ticks to 100 ns: `t * numer / (denom * 100)`, one floor division (the system call's
/// count, vmmate-nt's `ticks_100ns`).
#[inline(always)]
fn ticks_100ns(t: u64, numer: u64, den100: u64) -> u64 {
    match t.checked_mul(numer) {
        Some(x) => x / den100,
        None => (t as u128 * numer as u128 / den100 as u128) as u64,
    }
}

#[inline(always)]
fn direct_now(d: u64) -> i64 {
    // SAFETY: plain libc call (reads the commpage and the counter register).
    let t = unsafe { mach_continuous_time() };
    ticks_100ns(t, d >> 32, d & 0xffff_ffff) as i64
}

fn call_nt(f: u64, counter: &mut i64, freq: *mut i64) -> bool {
    // SAFETY: f is ntdll.so's NtQueryPerformanceCounter (this signature) or a test double;
    // host pointers.
    unsafe {
        let f: NtQpc = std::mem::transmute(f as usize);
        f(counter, freq) == 0
    }
}

/// Install the unix `NtQueryPerformanceCounter` (0: none, every call declines). The count is
/// then read from the host's continuous clock directly when that gives the system call's
/// values: its frequency is [`QPC_FREQUENCY`], and three direct reads each fall between two
/// system-call reads taken around it, less than 1 ms apart. Otherwise every read calls `f`.
/// `VMMATE_X86_NDLL_QPC_DIRECT=0` always calls it.
pub fn set_nt_qpc(f: u64) {
    NT_QPC.store(f, Ordering::Relaxed);
    DIRECT.store(0, Ordering::Relaxed);
    if f == 0 || std::env::var("VMMATE_X86_NDLL_QPC_DIRECT").is_ok_and(|v| v == "0") {
        return;
    }
    let mut tb = [0u32; 2];
    // SAFETY: plain libc call.
    if unsafe { mach_timebase_info(&mut tb) } != 0 || tb[0] == 0 || tb[1] == 0 {
        return;
    }
    let d = ((tb[0] as u64) << 32) | (tb[1] as u64 * 100);
    let (mut a, mut b, mut freq) = (0i64, 0i64, 0i64);
    if !call_nt(f, &mut a, &mut freq) || freq != QPC_FREQUENCY {
        return;
    }
    for _ in 0..3 {
        if !call_nt(f, &mut a, std::ptr::null_mut()) {
            return;
        }
        let m = direct_now(d);
        if !call_nt(f, &mut b, std::ptr::null_mut()) || !(a <= m && m <= b && b - a < 10_000) {
            return;
        }
    }
    DIRECT.store(d, Ordering::Relaxed);
}

/// The clock is read directly (for the report and the tests).
pub fn qpc_direct() -> bool {
    DIRECT.load(Ordering::Relaxed) != 0
}

/// An 8-byte guest output the native code may write with one store: above the low 64 KiB
/// and not crossing a page (a fault then changes nothing, and declines).
#[inline(always)]
fn ok_out8(p: u32) -> bool {
    p >= MIN_PTR && p & 0xfff <= 0xff8
}

#[inline(always)]
fn wr64(a: u32, v: i64) {
    // SAFETY: an output the caller checked with ok_out8 (a fault declines, nothing written).
    unsafe { std::ptr::write_unaligned(gp(a) as *mut i64, v) }
}

/// `BOOL QueryPerformanceCounter(LARGE_INTEGER *)` / `RtlQueryPerformanceCounter`: TRUE.
pub fn query_performance_counter(p: u32) -> Option<u32> {
    if !ok_out8(p) {
        return None;
    }
    let d = DIRECT.load(Ordering::Relaxed);
    let c = if d != 0 {
        direct_now(d)
    } else {
        let f = NT_QPC.load(Ordering::Relaxed);
        let mut c = 0;
        if f == 0 || !call_nt(f, &mut c, std::ptr::null_mut()) {
            return None;
        }
        c
    };
    wr64(p, c);
    Some(1)
}

// ---- SLists (32-bit SLIST_HEADER) ----

/// `Depth` + 1 and `Sequence` + 1 of a header's high half, each wrapping at 16 bits.
#[inline(always)]
fn hi_push(hi: u32) -> u32 {
    (hi & 0xffff).wrapping_add(1) & 0xffff | (hi >> 16).wrapping_add(1) << 16
}

/// `Depth` - 1 and `Sequence` + 1, each wrapping at 16 bits.
#[inline(always)]
fn hi_pop(hi: u32) -> u32 {
    (hi & 0xffff).wrapping_sub(1) & 0xffff | (hi >> 16).wrapping_add(1) << 16
}

/// The header at `h` as one atomic (8-byte aligned, above the low 64 KiB), or None.
#[inline(always)]
fn header(h: u32) -> Option<&'static AtomicU64> {
    if h < MIN_PTR || h & 7 != 0 {
        return None;
    }
    // SAFETY: an aligned 8-byte guest object the caller passed (the x86 code would use it
    // with LOCK CMPXCHG8B, which the translator emits as the same 8-byte CASAL).
    Some(unsafe { AtomicU64::from_ptr(gp(h) as *mut u64) })
}

/// `PSLIST_ENTRY InterlockedPushEntrySList(PSLIST_HEADER, PSLIST_ENTRY)`: the previous first
/// entry. The entry must be writable at its first 4 bytes: that write precedes the swap, and
/// a fault there declines with the list unchanged.
pub fn slist_push(h: u32, e: u32) -> Option<u32> {
    let hd = header(h)?;
    if e < MIN_PTR || e & 3 != 0 {
        return None;
    }
    let mut old = hd.load(Ordering::Relaxed);
    loop {
        wr32(e, old as u32);
        let new = e as u64 | (hi_push((old >> 32) as u32) as u64) << 32;
        match hd.compare_exchange_weak(old, new, Ordering::SeqCst, Ordering::Relaxed) {
            Ok(_) => return Some(old as u32),
            Err(v) => old = v,
        }
    }
}

/// `PSLIST_ENTRY InterlockedPopEntrySList(PSLIST_HEADER)`: the first entry, or NULL. Reading
/// the first entry's link can fault when another thread popped and freed it in between (the
/// race Windows resolves by retrying the pop): that declines, and the x86 code retries.
pub fn slist_pop(h: u32) -> Option<u32> {
    let hd = header(h)?;
    let mut old = hd.load(Ordering::Acquire);
    loop {
        let first = old as u32;
        if first == 0 {
            return Some(0);
        }
        if first < MIN_PTR {
            return None;
        }
        let next = rd32(first);
        let new = next as u64 | (hi_pop((old >> 32) as u32) as u64) << 32;
        match hd.compare_exchange_weak(old, new, Ordering::SeqCst, Ordering::Acquire) {
            Ok(_) => return Some(first),
            Err(v) => old = v,
        }
    }
}

/// `PSLIST_ENTRY InterlockedFlushSList(PSLIST_HEADER)`: the old chain; the list empty with
/// `Depth` 0 (an empty list is left as it is).
pub fn slist_flush(h: u32) -> Option<u32> {
    let hd = header(h)?;
    let mut old = hd.load(Ordering::Acquire);
    loop {
        if old as u32 == 0 {
            return Some(0);
        }
        let seq = ((old >> 48) as u32).wrapping_add(1) & 0xffff;
        let new = (seq as u64) << 48;
        match hd.compare_exchange_weak(old, new, Ordering::SeqCst, Ordering::Acquire) {
            Ok(_) => return Some(old as u32),
            Err(v) => old = v,
        }
    }
}

/// `USHORT QueryDepthSList(PSLIST_HEADER)`.
pub fn slist_depth(h: u32) -> Option<u32> {
    Some((header(h)?.load(Ordering::Relaxed) >> 32) as u32 & 0xffff)
}

#[cfg(test)]
mod tests {
    use super::model::*;
    use super::*;
    use crate::guest::test_base;

    /// A zeroed 4 KiB TEB at guest `teb` (and its expansion array at `teb + 0x2000` if `exp`).
    fn teb_at(teb: u32, exp: bool) {
        test_base();
        crate::guest::zero(teb, 0x3000);
        if exp {
            wr32(teb + TEB_TLS_EXPANSION, teb + 0x2000);
        }
    }

    #[test]
    fn tls_slots_and_last_error() {
        let teb = 0x4800_0000;
        teb_at(teb, false);
        for i in 0..TLS_MINIMUM_AVAILABLE {
            assert_eq!(tls_set(teb, i, 0x1000 + i), Some(1));
        }
        set_last_error(teb, 77);
        assert_eq!(tls_set(teb, 5, 0x55), Some(1));
        assert_eq!(get_last_error(teb), 77, "a set leaves the last error");
        assert_eq!(tls_get(teb, 5), Some(0x55));
        assert_eq!(get_last_error(teb), 0, "a get clears it");
        assert_eq!(rd32(teb + TEB_TLS_SLOTS + 4 * 63), 0x1000 + 63);
        // LastStatusValue is never touched
        wr32(teb + TEB_LAST_STATUS, 0xc000_0001);
        set_last_error(teb, 5);
        assert_eq!(rd32(teb + TEB_LAST_STATUS), 0xc000_0001);
    }

    #[test]
    fn tls_expansion_and_slow_paths() {
        let teb = 0x4801_0000;
        teb_at(teb, false);
        set_last_error(teb, 9);
        // no array yet: the x86 code answers (and a set allocates it); nothing changed
        assert_eq!(tls_get(teb, 64), None);
        assert_eq!(tls_set(teb, 64, 1), None);
        assert_eq!(get_last_error(teb), 9);
        // invalid indices
        for idx in [64 + 1024, 0x7fff_ffff, u32::MAX] {
            assert_eq!(tls_get(teb, idx), None);
            assert_eq!(tls_set(teb, idx, 1), None);
        }
        teb_at(teb, true);
        assert_eq!(tls_set(teb, 64, 0xaa), Some(1));
        assert_eq!(tls_set(teb, 64 + 1023, 0xbb), Some(1));
        assert_eq!(rd32(teb + 0x2000), 0xaa);
        assert_eq!(rd32(teb + 0x2000 + 4 * 1023), 0xbb);
        set_last_error(teb, 9);
        assert_eq!(tls_get(teb, 64 + 1023), Some(0xbb));
        assert_eq!(get_last_error(teb), 0);
        assert_eq!(tls_get(teb, 64 + 1024), None);
    }

    fn hdr(h: u32) -> (u32, u32, u32) {
        let v = rd32(h + 4);
        (rd32(h), v & 0xffff, v >> 16)
    }

    /// The header after each operation, as the engine's x86 code leaves it (bindings off,
    /// observed): push/pop/flush of a non-empty list add 1 to Sequence; empty pop/flush
    /// write nothing; Depth and Sequence wrap separately.
    #[test]
    fn slist_matches_the_x86_code() {
        test_base();
        let (h, e) = (0x4802_0000u32, 0x4802_0100u32);
        crate::guest::zero(h, 0x200);
        assert_eq!(slist_pop(h), Some(0));
        assert_eq!(hdr(h), (0, 0, 0));
        assert_eq!(slist_push(h, e), Some(0));
        assert_eq!(hdr(h), (e, 1, 1));
        assert_eq!(slist_push(h, e + 4), Some(e));
        assert_eq!(hdr(h), (e + 4, 2, 2));
        assert_eq!(rd32(e + 4), e);
        assert_eq!(slist_depth(h), Some(2));
        assert_eq!(slist_pop(h), Some(e + 4));
        assert_eq!(hdr(h), (e, 1, 3));
        assert_eq!(slist_pop(h), Some(e));
        assert_eq!(hdr(h), (0, 0, 4));
        assert_eq!(slist_pop(h), Some(0));
        assert_eq!(hdr(h), (0, 0, 4));
        slist_push(h, e + 8);
        slist_push(h, e + 12);
        assert_eq!(hdr(h), (e + 12, 2, 6));
        assert_eq!(slist_flush(h), Some(e + 12));
        assert_eq!(hdr(h), (0, 0, 7));
        assert_eq!(slist_flush(h), Some(0));
        assert_eq!(hdr(h), (0, 0, 7));
        // wraps
        wr32(h, 0);
        wr32(h + 4, 0xfffe_ffff);
        assert_eq!(slist_push(h, e + 16), Some(0));
        assert_eq!(hdr(h), (e + 16, 0, 0xffff));
        assert_eq!(slist_pop(h), Some(e + 16));
        assert_eq!(hdr(h), (0, 0xffff, 0));
        // declines: a misaligned or low header, a low or misaligned entry
        assert_eq!(slist_push(h + 4, e), None);
        assert_eq!(slist_pop(0x100), None);
        assert_eq!(slist_push(h, 0x10), None);
        assert_eq!(slist_push(h, e + 2), None);
        assert_eq!(slist_depth(h + 2), None);
    }

    /// Four threads pushing and popping one list: every entry is popped exactly once.
    #[test]
    fn slist_threads() {
        test_base();
        let h = 0x4803_0000u32;
        crate::guest::zero(h, 0x10000);
        let ths: Vec<_> = (0..4u32)
            .map(|t| {
                std::thread::spawn(move || {
                    let mut got = 0u32;
                    for r in 0..2000u32 {
                        let mine = h + 0x100 + 16 * (t * 64 + r % 64);
                        if r < 64 {
                            slist_push(h, mine).unwrap();
                        } else if let Some(p) = slist_pop(h).filter(|&p| p != 0) {
                            got += 1;
                            slist_push(h, p).unwrap();
                        }
                    }
                    got
                })
            })
            .collect();
        for t in ths {
            t.join().unwrap();
        }
        let mut n = 0;
        while slist_pop(h).unwrap() != 0 {
            n += 1;
        }
        assert_eq!(n, 4 * 64);
        assert_eq!(slist_depth(h), Some(0));
    }

    unsafe extern "C" fn fake_qpc(c: *mut i64, f: *mut i64) -> u32 {
        // SAFETY: test pointers.
        unsafe {
            *c = 0x1_2345_6789;
            if !f.is_null() {
                *f = QPC_FREQUENCY;
            }
        }
        0
    }

    /// The system call's contract: 100 ns ticks of the continuous clock.
    unsafe extern "C" fn clock_qpc(c: *mut i64, f: *mut i64) -> u32 {
        let mut tb = [0u32; 2];
        // SAFETY: test pointers; libc calls.
        unsafe {
            mach_timebase_info(&mut tb);
            *c = (mach_continuous_time() as u128 * tb[0] as u128 / (tb[1] as u128 * 100)) as i64;
            if !f.is_null() {
                *f = QPC_FREQUENCY;
            }
        }
        0
    }

    #[test]
    fn qpc_writes_and_declines() {
        test_base();
        let p = 0x4804_0000u32;
        crate::guest::zero(p, 0x2000);
        set_nt_qpc(0);
        assert_eq!(query_performance_counter(p), None);
        // another clock than the host's: every read calls the system call's function
        set_nt_qpc(fake_qpc as NtQpc as usize as u64);
        assert!(!qpc_direct());
        assert_eq!(query_performance_counter(p), Some(1));
        assert_eq!((rd32(p), rd32(p + 4)), (0x2345_6789, 1));
        // NULL, low and page-crossing outputs: the x86 code (and its fault)
        assert_eq!(query_performance_counter(0), None);
        assert_eq!(query_performance_counter(0x1000), None);
        assert_eq!(query_performance_counter(p + 0xffc), None);
        assert_eq!(query_performance_counter(p + 0xff8), Some(1));
        // the host clock: read directly, between two system-call reads
        set_nt_qpc(clock_qpc as NtQpc as usize as u64);
        assert!(qpc_direct());
        for _ in 0..1000 {
            let mut a = 0;
            let mut b = 0;
            // SAFETY: test pointers.
            unsafe { clock_qpc(&mut a, std::ptr::null_mut()) };
            assert_eq!(query_performance_counter(p), Some(1));
            // SAFETY: test pointers: `b` is a local, the second argument may be null
            unsafe { clock_qpc(&mut b, std::ptr::null_mut()) };
            let m = rd32(p) as i64 | (rd32(p + 4) as i64) << 32;
            assert!(a <= m && m <= b, "{a} {m} {b}");
        }
        assert_eq!(
            ticks_100ns(u64::MAX, 125, 300),
            (u64::MAX as u128 * 125 / 300) as u64
        );
        assert_eq!(ticks_100ns(24_000_000, 125, 300), 10_000_000);
        set_nt_qpc(0);
    }
}

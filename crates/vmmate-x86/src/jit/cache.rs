//! Executable code cache: one MAP_JIT region, written with the per-thread W^X toggle
//! (`pthread_jit_write_protect_np`) and flushed from the instruction cache after each write.

use std::sync::atomic::{AtomicPtr, AtomicU32, AtomicU64, AtomicUsize, Ordering};

use super::host::{icache_invalidate, jit_write_protect};

pub struct CodeCache {
    pub base: usize,
    /// Bytes for translated blocks (the patch arena follows them).
    pub size: usize,
    pub used: usize,
    /// Out-of-line stubs written by the fault handler (back-patched misaligned ordered
    /// accesses), at `base + size`.
    patch_used: usize,
}

thread_local! {
    /// Open write windows of this thread ([`WriteWindow`]).
    static WRITE_DEPTH: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// This thread may write the MAP_JIT caches while it lives (`pthread_jit_write_protect_np`
/// is per thread): the outermost window makes them writable, its end execute-only again, so
/// writes inside it (a translation's push and the patches of the link that asked for it) do
/// not toggle each time. The thread must not run generated code while a window is open.
/// Writers from signal handlers (back-patching after a fault in generated code) cannot
/// interrupt an open window: the thread is not in generated code then.
pub struct WriteWindow(());

impl WriteWindow {
    pub fn open() -> WriteWindow {
        WRITE_DEPTH.with(|d| {
            let n = d.get();
            if n == 0 {
                // writable first, then the depth (as Drop: the depth never says writable
                // while the memory is execute-only)
                // the per-thread W^X toggle (writable)
                jit_write_protect(false);
                std::sync::atomic::compiler_fence(Ordering::SeqCst);
            }
            d.set(n + 1);
        });
        WriteWindow(())
    }
}

/// Open write windows of this thread (generated code must not run inside one).
pub fn write_depth() -> u32 {
    WRITE_DEPTH.with(|d| d.get())
}

impl Drop for WriteWindow {
    fn drop(&mut self) {
        let d = WRITE_DEPTH.with(|d| {
            let n = d.get() - 1;
            d.set(n);
            n
        });
        std::sync::atomic::compiler_fence(Ordering::SeqCst);
        if d == 0 {
            // the per-thread W^X toggle (execute-only)
            jit_write_protect(true);
        }
    }
}

/// Store `words` at `at` one 32-bit store each. Code that other threads may be executing (a
/// link's B/BL, a restored exit, a back-patched access) changes only through single-copy atomic
/// word stores: AArch64's rule for modifying live instructions. A memcpy may store a word in two
/// halves, and a thread executing the slot meanwhile fetched the new low half with the old high
/// half: a BL 256 KiB past the cache cursor into zeros (emu-10, Godot's cold-start crashes).
///
/// # Safety
/// `at..at + 4 * words.len()` is 4-byte aligned memory of a code cache, writable on this thread.
unsafe fn store_words(at: usize, words: &[u32]) {
    debug_assert!(at & 3 == 0, "unaligned code word {at:#x}");
    for (k, &w) in words.iter().enumerate() {
        // SAFETY: the caller's contract; an aligned word of the cache.
        unsafe { AtomicU32::from_ptr((at + 4 * k) as *mut u32).store(w, Ordering::Relaxed) };
    }
}

/// The window a loop head starts (XPERF-D2PLACE, `CodeCache::align`, docs/designs/x86-align.md).
pub const LOOP_ALIGN: usize = 64;

/// What the bytes [`CodeCache::align`] skips hold: BRK #0, so a stray branch there traps.
pub const PAD_WORD: u32 = 0xd420_0000;

/// The lowest byte offset in `code` (one block's words) that a direct branch inside it (B,
/// B.cond, CBZ/CBNZ, TBZ/TBNZ; never BL) branches back to: a loop head of the block. Branches
/// that leave the block are not counted.
pub fn back_target(code: &[u32]) -> Option<usize> {
    let sext = |v: u32, bits: u32| i64::from(((v << (32 - bits)) as i32) >> (32 - bits));
    code.iter()
        .enumerate()
        .filter_map(|(k, &w)| {
            let d = if w & 0xfc00_0000 == 0x1400_0000 {
                sext(w & 0x03ff_ffff, 26)
            } else if w & 0xff00_0010 == 0x5400_0000 || w & 0x7e00_0000 == 0x3400_0000 {
                sext((w >> 5) & 0x7_ffff, 19)
            } else if w & 0x7e00_0000 == 0x3600_0000 {
                sext((w >> 5) & 0x3fff, 14)
            } else {
                return None;
            };
            let t = k as i64 + d;
            (d <= 0 && t >= 0).then(|| t as usize * 4)
        })
        .min()
}

/// Bytes at the end of each cache reserved for fault-handler stubs.
pub const PATCH_ARENA: usize = 1 << 20;

/// Code ranges of every live cache, read by the alignment-fault and guest-fault handlers
/// (async-signal-safe: fixed slots of atomics, no locks). The primary table holds 256
/// `(start, end)` pairs; past it, [`register`] appends fixed-size [`RangeChunk`] blocks onto
/// [`OVERFLOW`] so registration never panics.
pub static RANGES: [AtomicU64; 512] = [const { AtomicU64::new(0) }; 512];
static RANGES_VERSIONS: [AtomicU64; 256] = [const { AtomicU64::new(0) }; 256];
/// One past the highest RANGES slot pair ever claimed (slots are reused from the bottom), so
/// [`contains`] scans only the pairs in use.
static HIGH: AtomicUsize = AtomicUsize::new(0);

/// Slots per overflow chunk (256 `(start, end)` pairs).
const CHUNK_SLOTS: usize = 512;
const CHUNK_PAIRS: usize = CHUNK_SLOTS / 2;
/// Bytes mapped for each overflow chunk (16 KiB: one Apple Silicon page, four 4 KiB pages).
const CHUNK_MAP: usize = 16384;

#[repr(C)]
struct RangeChunk {
    slots: [AtomicU64; CHUNK_SLOTS],
    versions: [AtomicU64; CHUNK_PAIRS],
    next: AtomicPtr<RangeChunk>,
}

const _: () = assert!(std::mem::size_of::<RangeChunk>() <= CHUNK_MAP);

/// Head of the lock-free, append-only overflow chain past [`RANGES`]: chunks are mapped
/// anonymously (read/write, never `MAP_JIT`) and never freed, so [`contains`] can walk them
/// safely from a signal handler.
static OVERFLOW: AtomicPtr<RangeChunk> = AtomicPtr::new(std::ptr::null_mut());

fn alloc_chunk() -> *mut RangeChunk {
    // SAFETY: fresh anonymous read/write mapping (not MAP_JIT); the OS zero-fills it, which
    // is a valid initial `RangeChunk` (all-zero `AtomicU64` slots/versions and null `next`).
    let p = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            CHUNK_MAP,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    };
    assert!(
        p != libc::MAP_FAILED,
        "vmmate-x86: code-cache range chunk allocation failed"
    );
    p.cast::<RangeChunk>()
}

fn try_claim(
    slots: &[AtomicU64],
    versions: &[AtomicU64],
    base: usize,
    size: usize,
) -> Option<usize> {
    debug_assert_eq!(slots.len(), versions.len() * 2);
    for k in (0..slots.len()).step_by(2) {
        if slots[k]
            .compare_exchange(0, base as u64, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            let version = &versions[k / 2];
            let Some(next_version) = version.load(Ordering::SeqCst).checked_add(1) else {
                slots[k].store(0, Ordering::SeqCst);
                continue;
            };
            version.store(next_version, Ordering::SeqCst);
            slots[k + 1].store((base + size) as u64, Ordering::SeqCst);
            return Some(k);
        }
    }
    None
}

fn register(base: usize, size: usize) {
    if let Some(k) = try_claim(&RANGES, &RANGES_VERSIONS, base, size) {
        HIGH.fetch_max(k + 2, Ordering::SeqCst);
        return;
    }
    let mut link = &OVERFLOW;
    loop {
        let mut p = link.load(Ordering::Acquire);
        if p.is_null() {
            let fresh = alloc_chunk();
            // SAFETY: `fresh` is an unpublished page-aligned `RangeChunk` owned solely by
            // this thread until the Release CAS below succeeds.
            let claimed = unsafe {
                let chunk = &*fresh;
                try_claim(&chunk.slots, &chunk.versions, base, size)
            };
            debug_assert_eq!(claimed, Some(0));
            match link.compare_exchange(
                std::ptr::null_mut(),
                fresh,
                Ordering::Release,
                Ordering::Acquire,
            ) {
                Ok(_) => return,
                Err(other) => {
                    // SAFETY: `fresh` was never published; unmap our losing allocation.
                    unsafe { libc::munmap(fresh.cast::<libc::c_void>(), CHUNK_MAP) };
                    p = other;
                }
            }
        }
        // SAFETY: chunks published onto `OVERFLOW` / `next` are valid `RangeChunk`s that are
        // never freed.
        let chunk = unsafe { &*p };
        if try_claim(&chunk.slots, &chunk.versions, base, size).is_some() {
            return;
        }
        link = &chunk.next;
    }
}

fn unregister_in(slots: &[AtomicU64], base: usize) {
    for k in (0..slots.len()).step_by(2) {
        if slots[k].load(Ordering::SeqCst) == base as u64 {
            slots[k + 1].store(0, Ordering::SeqCst);
            slots[k].store(0, Ordering::SeqCst);
        }
    }
}

fn unregister(base: usize) {
    unregister_in(&RANGES, base);
    let mut p = OVERFLOW.load(Ordering::Acquire);
    while !p.is_null() {
        // SAFETY: chunks on the overflow chain are never freed.
        let chunk = unsafe { &*p };
        unregister_in(&chunk.slots, base);
        p = chunk.next.load(Ordering::Acquire);
    }
}

#[inline(always)]
fn slot_contains(
    start: &AtomicU64,
    version: &AtomicU64,
    pc: u64,
    end: impl FnOnce() -> u64,
) -> bool {
    let v = version.load(Ordering::SeqCst);
    let s = start.load(Ordering::SeqCst);
    s != 0 && pc >= s && pc < end() && version.load(Ordering::SeqCst) == v
}

fn contains_in(slots: &[AtomicU64], versions: &[AtomicU64], high: usize, pc: u64) -> bool {
    debug_assert_eq!(slots.len(), versions.len() * 2);
    (0..high).step_by(2).rev().any(|k| {
        slot_contains(&slots[k], &versions[k / 2], pc, || {
            slots[k + 1].load(Ordering::SeqCst)
        })
    })
}

/// Is `pc` inside generated code?
pub fn contains(pc: u64) -> bool {
    let high = HIGH.load(Ordering::SeqCst).min(RANGES.len());
    if contains_in(&RANGES, &RANGES_VERSIONS, high, pc) {
        return true;
    }
    let mut p = OVERFLOW.load(Ordering::Acquire);
    while !p.is_null() {
        // SAFETY: chunks on the overflow chain are never freed.
        let chunk = unsafe { &*p };
        if contains_in(&chunk.slots, &chunk.versions, chunk.slots.len(), pc) {
            return true;
        }
        p = chunk.next.load(Ordering::Acquire);
    }
    false
}

impl CodeCache {
    pub fn new(size: usize) -> CodeCache {
        // SAFETY: fresh anonymous mapping.
        let p = unsafe {
            libc::mmap(
                // above 4 GB: the low 4 GB belong to 32-bit guests (WoW64)
                0x10_0000_0000 as *mut libc::c_void,
                size,
                libc::PROT_READ | libc::PROT_WRITE | libc::PROT_EXEC,
                libc::MAP_PRIVATE | libc::MAP_ANON | super::host::MAP_JIT,
                -1,
                0,
            )
        };
        assert!(
            p != libc::MAP_FAILED,
            "MAP_JIT code cache allocation failed"
        );
        register(p as usize, size);
        if std::env::var_os("VMMATE_X86_TRACE").is_some() {
            eprintln!("vmmate-x86: code cache {:p}..{:#x}", p, p as usize + size);
        }
        CodeCache {
            base: p as usize,
            size: size - PATCH_ARENA,
            used: 0,
            patch_used: 0,
        }
    }

    pub fn remaining(&self) -> usize {
        self.size - self.used
    }

    /// Address the next allocation will get.
    pub fn cursor(&self) -> usize {
        self.base + self.used
    }

    /// Move the cursor forward so that byte `off` of the next push lands in the first 16 bytes
    /// of a [`LOOP_ALIGN`]-byte window (XPERF-D2PLACE, docs/designs/x86-align.md); the cursor
    /// stays 16-byte aligned. Returns the bytes skipped, 0 when they would not fit. The skipped
    /// bytes lie past the cursor: no link, table entry, return ring or exit ever points there;
    /// they hold [`PAD_WORD`] (a flush reuses space that held code).
    pub fn align(&mut self, off: usize) -> usize {
        let pad = (LOOP_ALIGN - (self.cursor() + (off & !15)) % LOOP_ALIGN) % LOOP_ALIGN;
        if pad == 0 || self.used + pad > self.size {
            return 0;
        }
        let at = self.cursor();
        // SAFETY: `at..at+pad` lies inside our MAP_JIT region past the cursor (unreachable, as in
        // push), writable in the window; the icache is invalidated for it.
        unsafe {
            let w = WriteWindow::open();
            for k in 0..pad / 4 {
                (at as *mut u32).add(k).write(PAD_WORD);
            }
            drop(w);
            icache_invalidate(at, pad);
        }
        self.used += pad;
        pad
    }

    /// Append `words` (must fit) and return their address.
    ///
    /// Invariant: the bytes past the cursor are unreachable by any thread (no link, table entry,
    /// return ring or exit points there yet; the cursor only moves back in [`Self::reset`], which
    /// runs with no thread in generated code, and a full cache is retired, never reused), so a
    /// push is a plain (vectorised) copy. Code that may be live changes only via [`Self::write`]
    /// (single 32-bit stores).
    pub fn push(&mut self, words: &[u32]) -> usize {
        let at = self.cursor();
        let bytes = words.len() * 4;
        assert!(self.used + bytes <= self.size, "code cache overflow");
        if super::lockprof::on() {
            self.push_profiled(at, words);
        } else {
            // SAFETY: `at..at+bytes` lies inside our MAP_JIT region past the cursor (unreachable,
            // the invariant above), writable in the window; the icache is invalidated for it.
            unsafe {
                let w = WriteWindow::open();
                std::ptr::copy_nonoverlapping(words.as_ptr(), at as *mut u32, words.len());
                drop(w);
                icache_invalidate(at, bytes);
            }
        }
        self.used += (bytes + 15) & !15;
        at
    }

    /// [`Self::push`]'s copy timing its parts (`VMMATE_X86_LOCKPROF`).
    fn push_profiled(&mut self, at: usize, words: &[u32]) {
        use super::lockprof::*;
        use std::sync::atomic::Ordering::Relaxed;
        let end = at + words.len() * 4;
        // the first write to a 16 KiB page: the push's end crosses into a page the cursor
        // never reached
        let first = (end - 1) >> 14 != (at.saturating_sub(1)) >> 14 || at & 0x3fff == 0;
        let t0 = std::time::Instant::now();
        let w = WriteWindow::open();
        let t1 = std::time::Instant::now();
        // SAFETY: as in push (fresh code past the cursor).
        unsafe { std::ptr::copy_nonoverlapping(words.as_ptr(), at as *mut u32, words.len()) };
        let t2 = std::time::Instant::now();
        drop(w);
        let t3 = std::time::Instant::now();
        // SAFETY: as in push.
        unsafe { icache_invalidate(at, words.len() * 4) };
        let t4 = std::time::Instant::now();
        let ns = |a: std::time::Instant, b: std::time::Instant| (b - a).as_nanos() as u64;
        PART_NS[WX_OFF].fetch_add(ns(t0, t1), Relaxed);
        PART_NS[COPY].fetch_add(ns(t1, t2), Relaxed);
        PART_NS[WX_ON].fetch_add(ns(t2, t3), Relaxed);
        PART_NS[ICACHE].fetch_add(ns(t3, t4), Relaxed);
        PUSHES.fetch_add(1, Relaxed);
        PUSH_BYTES.fetch_add((words.len() * 4) as u64, Relaxed);
        ic_sample(ns(t3, t4));
        if first {
            FIRST_TOUCHES.fetch_add(1, Relaxed);
            PART_NS[FIRST_TOUCH].fetch_add(ns(t0, t4), Relaxed);
        }
    }

    /// Overwrite code at `at` (patching).
    pub fn write(&mut self, at: usize, words: &[u32]) {
        if super::lockprof::on() {
            let t = std::time::Instant::now();
            self.write_raw(at, words);
            super::lockprof::PATCHES.fetch_add(1, Ordering::Relaxed);
            super::lockprof::PATCH_NS.fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
        } else {
            self.write_raw(at, words);
        }
    }

    /// One word at each of `at` (each inside the cache), in one write window, then one icache
    /// invalidation over the cache's used bytes (replace_cache's continuation patches).
    pub fn write_each(&mut self, words: &[(usize, u32)]) {
        if words.is_empty() {
            return;
        }
        // SAFETY: every address lies inside our MAP_JIT region, writable in the window; the
        // icache is invalidated for every byte in use, which covers them.
        unsafe {
            let w = WriteWindow::open();
            for &(at, word) in words {
                debug_assert!(at >= self.base && at + 4 <= self.base + self.used);
                store_words(at, &[word]);
            }
            drop(w);
            icache_invalidate(self.base, self.used);
        }
    }

    /// Store the 8-byte data word `v` at `at` (an inline cache's literal, jit/ic.rs): one
    /// single-copy atomic store, which generated code reads with one LDR (literal); ordered
    /// before the stores that follow it (the slot patch of the same fill). Data only: no
    /// icache invalidation.
    pub fn write_u64(&mut self, at: usize, v: u64) {
        debug_assert!(at & 7 == 0 && at >= self.base && at + 8 <= self.base + self.used);
        // SAFETY: an aligned word inside our MAP_JIT region, writable in the window.
        unsafe {
            let w = WriteWindow::open();
            AtomicU64::from_ptr(at as *mut u64).store(v, Ordering::Relaxed);
            std::sync::atomic::fence(Ordering::Release);
            drop(w);
        }
    }

    fn write_raw(&mut self, at: usize, words: &[u32]) {
        // SAFETY: `at..at+len` lies inside our MAP_JIT region, writable in the window; the
        // icache is invalidated for the written range.
        unsafe {
            let w = WriteWindow::open();
            store_words(at, words);
            drop(w);
            icache_invalidate(at, words.len() * 4);
        }
    }

    /// Forget everything after `keep` bytes (full flush).
    pub fn reset(&mut self, keep: usize) {
        self.used = keep;
        self.patch_used = 0;
    }

    /// Append a patch stub to the arena (fault handler); None when it is full.
    pub fn push_patch(&mut self, words: &[u32]) -> Option<usize> {
        let bytes = words.len() * 4;
        if self.patch_used + bytes > PATCH_ARENA {
            return None;
        }
        let at = self.base + self.size + self.patch_used;
        self.write(at, words);
        self.patch_used += bytes;
        Some(at)
    }

    /// Is `pc` inside this cache?
    pub fn holds(&self, pc: usize) -> bool {
        pc >= self.base && pc < self.base + self.size + PATCH_ARENA
    }
}

impl Drop for CodeCache {
    fn drop(&mut self) {
        unregister(self.base);
        // SAFETY: unmapping our own region (the patch arena after `size` included); no
        // generated code runs after the Jit is dropped.
        unsafe { libc::munmap(self.base as *mut libc::c_void, self.size + PATCH_ARENA) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    fn new_primary_table() -> ([AtomicU64; 512], [AtomicU64; 256]) {
        (
            [const { AtomicU64::new(0) }; 512],
            [const { AtomicU64::new(0) }; 256],
        )
    }

    fn new_range_chunk() -> RangeChunk {
        RangeChunk {
            slots: [const { AtomicU64::new(0) }; CHUNK_SLOTS],
            versions: [const { AtomicU64::new(0) }; CHUNK_PAIRS],
            next: AtomicPtr::new(std::ptr::null_mut()),
        }
    }

    fn assert_aba_reuse_rejects_gap(slots: &[AtomicU64], versions: &[AtomicU64]) {
        let a_base: usize = 0x1000;
        let a_size: usize = 0x1000;
        let b_base: usize = 0x3000;
        let b_size: usize = 0x1000;

        let k = try_claim(slots, versions, a_base, a_size).unwrap();
        assert_eq!(k, 0);

        for gap_pc in [
            (a_base + a_size) as u64,
            (a_base + a_size + 0x800) as u64,
            (b_base - 1) as u64,
        ] {
            let v_before = versions[k / 2].load(Ordering::SeqCst);
            let hit = slot_contains(&slots[k], &versions[k / 2], gap_pc, || {
                unregister_in(slots, a_base);
                assert_eq!(try_claim(slots, versions, b_base, b_size), Some(k));
                let b_end = slots[k + 1].load(Ordering::SeqCst);
                unregister_in(slots, b_base);
                assert_eq!(try_claim(slots, versions, a_base, a_size), Some(k));
                b_end
            });
            assert!(!hit);
            assert_eq!(slots[k].load(Ordering::SeqCst), a_base as u64);
            assert_eq!(
                slots[k + 1].load(Ordering::SeqCst),
                (a_base + a_size) as u64
            );
            assert_eq!(versions[k / 2].load(Ordering::SeqCst), v_before + 2);
        }

        let high = k + 2;
        assert!(!contains_in(slots, versions, high, (a_base - 1) as u64));
        assert!(contains_in(slots, versions, high, a_base as u64));
        assert!(contains_in(
            slots,
            versions,
            high,
            (a_base + a_size - 1) as u64
        ));
        assert!(!contains_in(
            slots,
            versions,
            high,
            (a_base + a_size) as u64
        ));
        assert!(!contains_in(slots, versions, high, (b_base - 1) as u64));
    }

    fn assert_partial_publication_interrupted(slots: &[AtomicU64], versions: &[AtomicU64]) {
        let base: u64 = 0x1000;
        let end: u64 = 0x2000;
        let base2: u64 = 0x3000;

        slots[0].store(base, Ordering::SeqCst);
        assert!(!contains_in(slots, versions, 2, base));

        let hit = slot_contains(&slots[0], &versions[0], base, || {
            versions[0].store(1, Ordering::SeqCst);
            slots[1].store(end, Ordering::SeqCst);
            slots[1].load(Ordering::SeqCst)
        });
        assert!(!hit);
        assert!(contains_in(slots, versions, 2, base));
        assert!(contains_in(slots, versions, 2, end - 1));
        assert!(!contains_in(slots, versions, 2, end));

        slots[2].store(base2, Ordering::SeqCst);
        versions[1].store(1, Ordering::SeqCst);
        assert!(!contains_in(slots, versions, 4, base2));

        slots[1].store(0, Ordering::SeqCst);
        assert!(!contains_in(slots, versions, 2, base));
    }

    fn assert_version_exhaustion(slots: &[AtomicU64], versions: &[AtomicU64]) {
        versions[0].store(u64::MAX - 1, Ordering::SeqCst);
        assert_eq!(try_claim(slots, versions, 0x1000, 0x1000), Some(0));
        assert_eq!(versions[0].load(Ordering::SeqCst), u64::MAX);
        assert!(contains_in(slots, versions, 2, 0x1000));
        assert!(contains_in(slots, versions, 2, 0x1fff));
        assert!(!contains_in(slots, versions, 2, 0x2000));

        unregister_in(slots, 0x1000);
        assert_eq!(slots[0].load(Ordering::SeqCst), 0);
        assert_eq!(slots[1].load(Ordering::SeqCst), 0);
        assert_eq!(versions[0].load(Ordering::SeqCst), u64::MAX);

        assert_eq!(try_claim(slots, versions, 0x2000, 0x1000), Some(2));
        assert_eq!(slots[0].load(Ordering::SeqCst), 0);
        assert_eq!(slots[1].load(Ordering::SeqCst), 0);
        assert_eq!(versions[0].load(Ordering::SeqCst), u64::MAX);
        assert!(contains_in(slots, versions, 4, 0x2000));
        assert!(!contains_in(slots, versions, 4, 0x1000));
    }

    #[test]
    fn contains_in_rejects_aba_reuse_gap_in_primary_and_chunk() {
        let (slots, versions) = new_primary_table();
        assert_aba_reuse_rejects_gap(&slots, &versions);

        let chunk = new_range_chunk();
        assert_aba_reuse_rejects_gap(&chunk.slots, &chunk.versions);
    }

    #[test]
    fn contains_in_rejects_partial_publication_in_primary_and_chunk() {
        let (slots, versions) = new_primary_table();
        assert_partial_publication_interrupted(&slots, &versions);

        let chunk = new_range_chunk();
        assert_partial_publication_interrupted(&chunk.slots, &chunk.versions);
    }

    #[test]
    fn try_claim_skips_exhausted_versions_without_wrap_in_primary_and_chunk() {
        let (slots, versions) = new_primary_table();
        assert_version_exhaustion(&slots, &versions);

        let chunk = new_range_chunk();
        assert_version_exhaustion(&chunk.slots, &chunk.versions);
    }

    /// `align` puts the given offset at the start of a 64-byte window whatever the cursor was,
    /// keeps the cursor 16-byte aligned, and never moves it back.
    #[test]
    fn align_puts_the_offset_at_a_window_start() {
        let mut c = CodeCache::new(1 << 21);
        for lead in 0..8usize {
            for off in [0usize, 4, 16, 20, 44, 64, 100, 200] {
                c.push(&vec![0xd503_201f; 1 + lead * 3]);
                let before = c.cursor();
                let pad = c.align(off);
                assert_eq!(c.cursor(), before + pad);
                for a in (before..c.cursor()).step_by(4) {
                    // SAFETY: a word of the live cache (readable as data).
                    let w = unsafe { *(a as *const u32) };
                    assert_eq!(w, PAD_WORD, "pad word at {a:#x}");
                }
                assert!(pad < LOOP_ALIGN && pad.is_multiple_of(16), "pad {pad}");
                assert_eq!(c.cursor() % 16, 0);
                assert!(
                    (c.cursor() + off) % LOOP_ALIGN < 16,
                    "lead {lead} off {off}"
                );
                assert_eq!(c.align(off), 0, "aligning twice moves nothing");
            }
        }
        // no room for the padding: nothing moves
        c.align(0);
        c.push(&[0xd503_201f]);
        let (at, size) = (c.cursor(), c.size);
        c.size = c.used + 32;
        assert_eq!(c.align(0), 0);
        assert_eq!(c.cursor(), at);
        c.size = size;
    }

    /// XPERF-CC128 (`Config::cc128`): a 128 MiB cache is exactly the B/BL reach. Code at its
    /// first word branches to the last word of the patch arena and back, and runs.
    #[cfg(target_arch = "aarch64")]
    #[test]
    fn branches_span_a_128_mib_cache() {
        const RET: u32 = 0xd65f_03c0;
        let mut c = CodeCache::new(128 << 20);
        assert_eq!(c.size, (128 << 20) - PATCH_ARENA);
        let base = c.cursor();
        let last = c.base + (128 << 20) - 4;
        let at = c.push(&[super::super::a64::b_word(base, last), RET]);
        assert_eq!(at, base);
        c.write(last, &[super::super::a64::b_word(last, base + 4)]);
        // SAFETY: base holds B last; last holds B base+4, which holds RET: a leaf that returns
        // to its caller, with this thread's write windows closed.
        let f: extern "C" fn() = unsafe { std::mem::transmute(base) };
        f();
    }

    /// `back_target` finds the lowest target of a backward branch inside the block and ignores
    /// forward branches, calls and branches out of the block.
    #[test]
    fn back_target_finds_loop_heads() {
        let nop = 0xd503_201fu32;
        // b.ne -2 words at word 3: head at byte 4
        assert_eq!(back_target(&[nop, nop, nop, 0x54ff_ffc1]), Some(4));
        // b -3 words at word 3: head 0
        assert_eq!(back_target(&[nop, nop, nop, 0x17ff_fffd]), Some(0));
        // cbnz x1, -1 word; tbnz w1, #0, -2 words: lowest wins
        assert_eq!(back_target(&[nop, nop, 0xb5ff_ffe1, 0x37ff_ffc1]), Some(4));
        // forward b.ne, a backward bl, a b out of the block (before its start): none
        assert_eq!(
            back_target(&[nop, 0x5400_0041, 0x97ff_ffff, 0x17ff_fff0]),
            None
        );
        // b . (a branch to itself)
        assert_eq!(back_target(&[nop, 0x1400_0000]), Some(4));
    }

    /// A patch of a live instruction (a link's BL, an exit restored) is one 32-bit store: another
    /// core executing the slot meanwhile sees the old or the new word, never a mix (emu-10: the
    /// word went through memcpy, stored in halves, and a thread ran a BL with the new low half
    /// and the old high half, 256 KiB past the cache cursor into zeros: Godot's cold-start SIGILL).
    #[test]
    fn patches_are_single_stores() {
        let mut c = CodeCache::new(1 << 21);
        let at = c.push(&[0xd503_201f; 4]);
        // BL forward (high half 0x9400) and BL backward (0x97ff): both halves differ
        const A: u32 = 0x9400_1234;
        const B: u32 = 0x97ff_5678;
        c.write(at, &[A]);
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let s2 = stop.clone();
        let reader = std::thread::spawn(move || {
            let (mut bad, mut n) = (0u64, 0u64);
            // SAFETY: a word of the live cache (readable as data).
            let w = unsafe { AtomicU32::from_ptr(at as *mut u32) };
            while !s2.load(Ordering::Relaxed) {
                let v = w.load(Ordering::Relaxed);
                n += 1;
                if v != A && v != B {
                    bad += 1;
                }
            }
            (bad, n)
        });
        let t0 = std::time::Instant::now();
        let mut k = 0u64;
        let (wa, wb) = ([A], [B]);
        while t0.elapsed().as_millis() < 500 {
            // (a slice of unknown length, as the link and restore paths pass: no inlined store)
            let w: &[u32] = std::hint::black_box(if k & 1 == 0 { &wb } else { &wa });
            c.write(at, w);
            k += 1;
        }
        stop.store(true, Ordering::Relaxed);
        let (bad, n) = reader.join().unwrap();
        assert!(n > 1000 && k > 1000, "no race: {n} reads, {k} writes");
        assert_eq!(bad, 0, "torn instruction words in {n} reads ({k} writes)");
    }
}

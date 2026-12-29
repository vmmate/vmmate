// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-ntmem/LICENSE)
//! The Rust VM's sequence word: lock-free readers of the address-space map and the page table
//! (docs/designs/rust-vm.md section 5 "Locking target"; docs/designs/opt-launch-vm-seqlock.md).
//!
//! **Writers.** Every hold of Wine's `virtual_mutex` is a writer section: ntdll calls
//! [`Seq::enter`] right after taking the mutex and [`Seq::leave`] right before releasing it
//! (patch 0275 wraps the mutex's lock primitives in virtual.c, so no hold is missed). Everything a
//! lock-free reader reads (the map, the page table, the broken flag) is changed only inside a
//! section. Sections nest: the mutex is recursive, and the fault handler takes it inside a section
//! the same thread has open.
//!
//! **One word, one instruction per edge.** The low 16 bits count the open sections, the bits above
//! count the sections ever entered. `enter` adds both at once and `leave` subtracts one open
//! section, each a single atomic read-modify-write (one LSE `ldadd` on Apple Silicon), so a
//! signal handler that runs its own section between any two instructions of an interrupted one
//! leaves the word exact. (With a separate depth counter and generation, a handler between the two
//! updates could change memory while the word claimed nothing was open.)
//!
//! **Readers** ([`Seq::read`]): load the word; if any section is open, answer "take the lock" at
//! once instead of waiting (the open section may belong to this very thread, interrupted by the
//! signal handler that is now reading); otherwise read, then check the word is unchanged. Unchanged
//! means no section was open when the read began and none was entered before it ended, so every
//! value read is the state between two sections: the answer equals what the locked path would have
//! given at that point. A change retries a few times, then the caller takes the lock.
//!
//! **Ordering.** `enter`: the read-modify-write, then a release fence, so a reader that sees any
//! write of the section (through its acquire fence) also sees the word changed. `leave`: a release
//! read-modify-write after the section's writes, so a reader whose first load sees it sees them
//! all. The reader: acquire load, the reads, an acquire fence, a relaxed load. The map and table
//! reads themselves are volatile/plain loads of words that writers store whole (pointers, `usize`,
//! bytes): a multi-word value read during a change can be torn, which the unchanged-word check
//! rejects, and the readers only index arrays they clamp first (vmspace.rs `racy_around`).
//!
//! **Placement.** The word sits alone on its 128-byte line (Apple Silicon's line size): readers on
//! every core keep a shared copy, written only on section edges.

use core::sync::atomic::{AtomicU64, Ordering, fence};

const OPEN_MASK: u64 = 0xffff;
const ENTERED: u64 = 1 << 16;

/// Reads retried after a change before the caller takes the lock.
pub const TRIES: u32 = 4;

#[repr(C, align(128))]
pub struct Seq {
    w: AtomicU64,
    /// Unbalanced leaves repaired by [`Seq::leave`] (written only then: same line, no cost).
    underflows: AtomicU64,
}

impl Default for Seq {
    fn default() -> Self {
        Self::new()
    }
}

impl Seq {
    pub const fn new() -> Seq {
        Seq {
            w: AtomicU64::new(0),
            underflows: AtomicU64::new(0),
        }
    }

    /// A writer section begins (the caller holds the writer lock). Async-signal-safe.
    #[inline]
    pub fn enter(&self) {
        self.w.fetch_add(ENTERED + 1, Ordering::Relaxed);
        fence(Ordering::Release);
    }

    /// The writer section ends (before the caller releases the lock). Async-signal-safe.
    ///
    /// A leave with no section open (a hold that began before the sections were counted, or a
    /// lock path left unwrapped) would borrow from the entered count and leave the open count at
    /// 0xffff, sending every reader to the lock for the rest of the process. It is repaired in
    /// every build: the borrow is given back plus one entered section, so the open count is 0
    /// again and any read that overlapped the unbalanced hold fails its check; and it is counted
    /// ([`Seq::underflows`], the `seq-underflows` key of the VMMATE_RUST_VM_STATS line).
    /// Returns true for such a repaired leave: reads that completed during the uncounted hold
    /// were already accepted, so the caller stops trusting lock-free reads.
    #[inline]
    pub fn leave(&self) -> bool {
        let mut cur = self.w.load(Ordering::Relaxed);
        loop {
            let under = cur & OPEN_MASK == 0;
            let new = if under {
                cur.wrapping_add(ENTERED)
            } else {
                cur - 1
            };
            match self
                .w
                .compare_exchange_weak(cur, new, Ordering::Release, Ordering::Relaxed)
            {
                Ok(_) => {
                    if under {
                        self.underflows.fetch_add(1, Ordering::Relaxed);
                    }
                    return under;
                }
                Err(seen) => cur = seen,
            }
        }
    }

    /// Unbalanced leaves repaired so far.
    pub fn underflows(&self) -> u64 {
        self.underflows.load(Ordering::Relaxed)
    }

    /// Run `f`, a read of state only sections change, until it ran with no section open or entered:
    /// `Some(answer)`; `None` when a section was open (never waits for it) or every one of
    /// `tries` reads overlapped a change. `f` must tolerate torn values (bounded loops, clamped
    /// indexes); its answer is used only when the check passes. Async-signal-safe if `f` is.
    #[inline]
    pub fn read<T>(&self, tries: u32, mut f: impl FnMut() -> T) -> Option<T> {
        for _ in 0..tries {
            let w1 = self.w.load(Ordering::Acquire);
            if w1 & OPEN_MASK != 0 {
                return None;
            }
            let r = f();
            fence(Ordering::Acquire);
            if self.w.load(Ordering::Relaxed) == w1 {
                return Some(r);
            }
            core::hint::spin_loop();
        }
        None
    }

    /// Open sections right now (tests, diagnostics).
    pub fn open(&self) -> u64 {
        self.w.load(Ordering::Relaxed) & OPEN_MASK
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vmquery::{
        self, MEM_COMMIT, MEM_FREE, Mbi, PAGE_READONLY, PAGE_READWRITE, Racy, STATUS_SUCCESS,
        VPROT_COMMITTED, VPROT_READ, VPROT_WRITE,
    };
    use crate::vmspace::{Space, View};
    use crate::vprot::Table;
    use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize};
    use std::sync::{Arc, Barrier, Mutex};
    use std::time::{Duration, Instant};

    const LIMIT: usize = 0x7fff_ffff_0000;
    const RW: u8 = VPROT_READ | VPROT_WRITE | VPROT_COMMITTED;
    const RO: u8 = VPROT_READ | VPROT_COMMITTED;

    /// The state a writer guards, shared with lock-free readers like vm.rs's statics.
    struct Vm {
        seq: Seq,
        lock: Mutex<()>,
        space: std::cell::UnsafeCell<Space>,
        table: Table,
    }
    // SAFETY: the space is changed only under `lock` and inside a `seq` section, like vm.rs's SPACE.
    unsafe impl Sync for Vm {}

    impl Vm {
        fn new() -> Arc<Vm> {
            Arc::new(Vm {
                seq: Seq::new(),
                lock: Mutex::new(()),
                space: std::cell::UnsafeCell::new(Space::new()),
                table: Table::new(1 << 24),
            })
        }
        /// One writer section: the lock, then enter/leave around `f` (what patch 0275 does).
        fn write(&self, f: impl FnOnce(&mut Space, &Table)) {
            let _g = self.lock.lock().unwrap();
            self.seq.enter();
            // SAFETY: exclusive under the lock; readers use only the racy path.
            f(unsafe { &mut *self.space.get() }, &self.table);
            self.seq.leave();
        }
        fn query(&self, addr: usize) -> Option<(u32, Mbi)> {
            self.seq.read(TRIES, || {
                let mut m = Mbi::default();
                let st = vmquery::query(
                    &Racy(self.space.get() as *const Space),
                    &self.table,
                    addr,
                    LIMIT,
                    &mut m,
                );
                (st, m)
            })
        }
    }

    fn rw_view(vm: &Vm, base: usize, size: usize) {
        vm.write(|s, t| {
            t.set(base >> 12, (base + size) >> 12, RW);
            s.insert(View {
                base,
                size,
                prot: RW as u32,
                cookie: 0,
            })
            .unwrap();
        });
    }

    #[test]
    fn open_section_answers_take_the_lock() {
        let s = Seq::new();
        assert_eq!(s.read(TRIES, || 7), Some(7));
        s.enter();
        assert_eq!(s.read(TRIES, || 7), None);
        s.enter(); // nested (recursive mutex, fault handler)
        s.leave();
        assert_eq!(s.read(TRIES, || 7), None, "still one section open");
        s.leave();
        assert_eq!(s.open(), 0);
        assert_eq!(s.read(TRIES, || 7), Some(7));
        // a change during the read fails every try
        let mut n = 0;
        assert_eq!(
            s.read(TRIES, || {
                n += 1;
                s.enter();
                s.leave();
            }),
            None
        );
        assert_eq!(n, TRIES);
    }

    /// A writer flips a 64 KiB view between RW and RO in two half-writes per section (so a torn
    /// read would see a 32 KiB region) and inserts and removes 200 filler views around it (chunk
    /// splits and merges, keys moving); four readers check every validated answer is one of the
    /// two states.
    #[test]
    fn stress_query_never_sees_a_half_change() {
        let vm = Vm::new();
        let b = 0x4000_0000usize;
        rw_view(&vm, b, 0x10000);
        let stop = Arc::new(AtomicBool::new(false));
        let answered = Arc::new(AtomicU64::new(0));
        let fell_back = Arc::new(AtomicU64::new(0));
        let start = Arc::new(Barrier::new(5));
        let mut readers = Vec::new();
        for r in 0..4usize {
            let (vm, stop, answered, fell_back, start) = (
                vm.clone(),
                stop.clone(),
                answered.clone(),
                fell_back.clone(),
                start.clone(),
            );
            readers.push(std::thread::spawn(move || {
                start.wait();
                let mut i = 0usize;
                while !stop.load(Ordering::Relaxed) {
                    i += 1;
                    let probe = b + ((i * 7 + r) % 16) * 0x1000;
                    match vm.query(probe) {
                        None => {
                            fell_back.fetch_add(1, Ordering::Relaxed);
                        }
                        Some((st, m)) => {
                            assert_eq!(st, STATUS_SUCCESS);
                            assert_eq!((m.base, m.alloc_base), (probe as u64, b as u64));
                            assert_eq!(m.state, MEM_COMMIT);
                            assert!(
                                m.protect == PAGE_READWRITE || m.protect == PAGE_READONLY,
                                "protect {:#x}",
                                m.protect
                            );
                            assert_eq!(
                                m.region_size,
                                (b + 0x10000 - probe) as u64,
                                "a half-applied change was answered"
                            );
                            answered.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    // the free gap below the view: its size moves with the fillers, never torn
                    if let Some((st, m)) = vm.query(b - 0x10_0000) {
                        assert_eq!(st, STATUS_SUCCESS);
                        assert_eq!(m.state, MEM_FREE);
                        let end = m.base + m.region_size;
                        assert!(
                            end == b as u64 || (end >= (b - 0x8_0000) as u64 && end < b as u64)
                        );
                    }
                }
            }));
        }
        start.wait();
        let t0 = Instant::now();
        let mut k = 0usize;
        while t0.elapsed() < Duration::from_millis(800) || answered.load(Ordering::Relaxed) < 1000 {
            k += 1;
            let v = if k.is_multiple_of(2) { RW } else { RO };
            vm.write(|_, t| {
                t.set(b >> 12, (b + 0x8000) >> 12, v);
                std::hint::black_box(());
                t.set((b + 0x8000) >> 12, (b + 0x10000) >> 12, v);
            });
            // fillers in the 512 KiB below the view: 100 inserted, then 100 removed
            let f = b - 0x8_0000 + (k % 100) * 0x1000;
            if (k / 100).is_multiple_of(2) {
                vm.write(|s, _| {
                    let _ = s.insert(View {
                        base: f,
                        size: 0x1000,
                        prot: 0,
                        cookie: 0,
                    });
                });
            } else {
                vm.write(|s, _| {
                    let _ = s.remove(f);
                });
            }
            assert!(
                t0.elapsed() < Duration::from_secs(30),
                "readers never answered"
            );
        }
        stop.store(true, Ordering::Relaxed);
        for t in readers {
            t.join().unwrap();
        }
        assert!(answered.load(Ordering::Relaxed) >= 1000);
        eprintln!(
            "seq stress: {} answered lock-free, {} took the lock, {k} writer rounds",
            answered.load(Ordering::Relaxed),
            fell_back.load(Ordering::Relaxed)
        );
    }

    /// Readers keep answering a fixed view exactly while a writer inserts 40,000 views far above
    /// it: chunks split, the directory is reallocated twice (512 -> 1024 -> 2048 chunks) and the
    /// old directories stay readable.
    #[test]
    fn stress_query_through_directory_growth() {
        let vm = Vm::new();
        let fixed = 0x10_0000usize;
        rw_view(&vm, fixed, 0x10000);
        let stop = Arc::new(AtomicBool::new(false));
        let answered = Arc::new(AtomicU64::new(0));
        let mut readers = Vec::new();
        for r in 0..3usize {
            let (vm, stop, answered) = (vm.clone(), stop.clone(), answered.clone());
            readers.push(std::thread::spawn(move || {
                let mut i = 0usize;
                while !stop.load(Ordering::Relaxed) {
                    i += 1;
                    if let Some((st, m)) = vm.query(fixed + 0x3000) {
                        assert_eq!(st, STATUS_SUCCESS);
                        assert_eq!(
                            (m.base, m.alloc_base, m.region_size, m.state),
                            ((fixed + 0x3000) as u64, fixed as u64, 0xd000, MEM_COMMIT)
                        );
                        answered.fetch_add(1, Ordering::Relaxed);
                    }
                    // somewhere among the inserted views: their own base or free, never another's
                    let slot = (i * 31 + r * 977) % 40_000;
                    let probe = 0x1_0000_0000 + slot * 0x10000 + 0x2000;
                    if let Some((st, m)) = vm.query(probe) {
                        assert_eq!(st, STATUS_SUCCESS);
                        if m.state != MEM_FREE {
                            assert_eq!(m.alloc_base, (probe - 0x2000) as u64);
                        }
                    }
                }
            }));
        }
        for i in 0..40_000usize {
            let base = 0x1_0000_0000 + i * 0x10000;
            rw_view(&vm, base, 0x4000);
        }
        stop.store(true, Ordering::Relaxed);
        for t in readers {
            t.join().unwrap();
        }
        // SAFETY: no writer is left.
        assert!(unsafe { &*vm.space.get() }.check());
        assert!(answered.load(Ordering::Relaxed) > 0);
    }

    /// Signal-handler re-entrancy on one thread (pthread_kill from a helper):
    /// - the handler runs a writer section (two half-writes) while the thread is between a
    ///   reader's loads: the interrupted read must never be answered half-changed;
    /// - the handler reads while the thread is inside its own writer section: it must answer
    ///   "take the lock" at once (waiting would deadlock).
    #[test]
    fn signal_handler_sections_and_reads() {
        static VM: std::sync::OnceLock<Arc<Vm>> = std::sync::OnceLock::new();
        static IN_SECTION: AtomicBool = AtomicBool::new(false);
        static HANDLER_RUNS: AtomicU64 = AtomicU64::new(0);
        static BAD: AtomicU64 = AtomicU64::new(0);
        static FLIP: AtomicU64 = AtomicU64::new(0);
        const B: usize = 0x2000_0000;

        extern "C" fn handler(_: libc::c_int) {
            let vm = VM.get().unwrap();
            HANDLER_RUNS.fetch_add(1, Ordering::Relaxed);
            if IN_SECTION.load(Ordering::Relaxed) {
                // the interrupted thread holds a section: a read must not wait for it
                if vm.seq.read(TRIES, || 1).is_some() {
                    BAD.fetch_add(1, Ordering::Relaxed);
                }
                return;
            }
            // nested writer section on the reader's own thread (no lock: the thread is the only writer)
            let v = if FLIP.fetch_add(1, Ordering::Relaxed).is_multiple_of(2) {
                RO
            } else {
                RW
            };
            vm.seq.enter();
            vm.table.set(B >> 12, (B + 0x8000) >> 12, v);
            vm.table.set((B + 0x8000) >> 12, (B + 0x10000) >> 12, v);
            vm.seq.leave();
        }

        let vm = VM.get_or_init(Vm::new).clone();
        rw_view(&vm, B, 0x10000);
        // SAFETY: installing a plain handler for SIGUSR2 (used by no other test of this crate);
        // the handler touches only atomics and the test's never-freed state.
        unsafe {
            let mut sa: libc::sigaction = core::mem::zeroed();
            sa.sa_sigaction = handler as *const () as usize;
            libc::sigemptyset(&mut sa.sa_mask);
            assert_eq!(
                libc::sigaction(libc::SIGUSR2, &sa, core::ptr::null_mut()),
                0
            );
        }
        let me = Arc::new(AtomicUsize::new(0));
        let done = Arc::new(AtomicBool::new(false));
        // SAFETY: pthread_self of this thread.
        me.store(unsafe { libc::pthread_self() } as usize, Ordering::Relaxed);
        let kicker = {
            let (me, done) = (me.clone(), done.clone());
            std::thread::spawn(move || {
                while !done.load(Ordering::Relaxed) {
                    // SAFETY: the test thread is alive until `done`, and has the handler.
                    unsafe {
                        libc::pthread_kill(
                            me.load(Ordering::Relaxed) as libc::pthread_t,
                            libc::SIGUSR2,
                        )
                    };
                    std::thread::sleep(Duration::from_micros(20));
                }
            })
        };
        let t0 = Instant::now();
        let mut answered = 0u64;
        while t0.elapsed() < Duration::from_millis(600)
            || HANDLER_RUNS.load(Ordering::Relaxed) < 200
        {
            // a reader interrupted by writer sections
            for i in 0..64usize {
                let probe = B + (i % 16) * 0x1000;
                if let Some((st, m)) = vm.query(probe) {
                    assert_eq!(st, STATUS_SUCCESS);
                    assert_eq!(m.region_size, (B + 0x10000 - probe) as u64, "torn answer");
                    answered += 1;
                }
            }
            // a writer section the handler's read lands in
            vm.seq.enter();
            IN_SECTION.store(true, Ordering::Relaxed);
            for _ in 0..2000 {
                std::hint::spin_loop();
            }
            IN_SECTION.store(false, Ordering::Relaxed);
            vm.seq.leave();
            assert!(t0.elapsed() < Duration::from_secs(30));
        }
        done.store(true, Ordering::Relaxed);
        kicker.join().unwrap();
        assert_eq!(
            BAD.load(Ordering::Relaxed),
            0,
            "a handler read was answered inside an open section"
        );
        assert_eq!(vm.seq.open(), 0);
        assert!(answered > 0);
    }

    /// An unbalanced leave is repaired and counted: readers keep answering lock-free afterwards,
    /// a read that overlapped it fails its check, and later sections nest as before.
    #[test]
    fn unbalanced_leave_is_repaired() {
        let s = Seq::new();
        s.leave();
        assert_eq!((s.open(), s.underflows()), (0, 1));
        assert_eq!(
            s.read(TRIES, || 7),
            Some(7),
            "readers must not fall back for good"
        );
        let mut tries = 0;
        assert_eq!(
            s.read(TRIES, || {
                tries += 1;
                s.leave();
            }),
            None,
            "a read overlapping an unbalanced hold is not answered"
        );
        assert_eq!((tries, s.underflows()), (TRIES, 1 + TRIES as u64));
        s.enter();
        s.enter();
        s.leave();
        assert_eq!(s.read(TRIES, || 7), None);
        s.leave();
        assert_eq!((s.open(), s.read(TRIES, || 7)), (0, Some(7)));
        assert_eq!(s.underflows(), 1 + TRIES as u64);
    }

    #[test]
    fn line_placement() {
        assert_eq!(core::mem::align_of::<Seq>(), 128);
        assert_eq!(core::mem::size_of::<Seq>(), 128);
    }
}

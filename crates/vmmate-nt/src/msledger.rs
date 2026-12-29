//! K8b (docs/designs/k8b-lifetime.md B): which process still holds which msync record references.
//!
//! The wineserver grants a client a reference to an msync record each time the client caches the
//! record of a handle (`get_obj_inproc_sync`); the client drops it with a message to the msync pump
//! when it stops using the record. A process that dies holding references never sends those
//! messages, so its records were never freed (~4.6 records per exitstress child, switch on).
//!
//! Processes are named by their **unix pid and pid version** (review F3; K8c: the version, from the
//! audit token, makes a reused pid another process): the server's grants and sweeps carry
//! `process->unix_pid` and the version read from the client's task port (`TASK_AUDIT_TOKEN`) and
//! are accepted only from the server's own pid; a client's release is
//! attributed by the audit token of its message, never by its payload, so no process can release
//! (or sweep) another's references. The ledger runs with `lifetime` on (the default,
//! `VMMATE_NT_OFF=lifetime` turns it off; or `VMMATE_MSYNC_LEDGER=1`); off, the pump behaves as
//! before K8b.
//!
//! The ledger is owned by the pump thread alone (grants arrive as messages from the server's main
//! thread on the same port as the clients' releases), so it needs no ordering beyond the port's
//! FIFO: a dead process's releases are queued before its sweep, a grant before any release of it.
//! Counts are signed: a release that overtakes its grant (a grant dropped on a full queue) nets
//! out. After a sweep the pid is marked dead: a release from it is late (the server saw the
//! process end while one of its threads still ran) and must not drop the reference a second
//! time; the mark (one per pid, holding the swept version) goes away with the next grant to that
//! pid under another version. A process's entries below zero are capped ([`NEG_CAP`]): past it
//! its releases still drop, untracked, so made-up releases cannot grow the table.
//!
//! Pump thread only (no allocator in this crate: the table is an anonymous mapping).

use core::sync::atomic::{AtomicU64, Ordering};

/// Index word of a process's "swept" mark (no msync index is this large: they are 28-bit). The
/// mark is one entry per unix pid, keyed with version 0, whose count is the swept version.
const DEAD: u32 = u32::MAX;
/// Index word of a process's count of entries below zero (K8c review: capped per process).
const NEG: u32 = u32::MAX - 1;
/// Entries below zero one process may have: a release without a grant is legitimate only when
/// its grant was dropped on a full queue (rare), so a process that sends thousands is not
/// counted further (its releases still drop, as before K8b) instead of growing the table.
pub const NEG_CAP: i64 = 4096;
const EMPTY: u128 = 0;
/// A deleted entry: lookups go past it.
const TOMB: u128 = u128::MAX;

#[derive(Clone, Copy)]
#[repr(C)]
struct Ent {
    key: u128,
    count: i64,
}

/// Open addressing over (pid, version, index) -> signed count, in an anonymous mapping (no
/// allocator in this crate); grown and rehashed by its one owner.
pub struct Ledger {
    ents: *mut Ent,
    cap: usize,
    used: usize,
    tombs: usize,
}

// SAFETY: the table is used by one thread at a time (the pump; tests use their own).
unsafe impl Send for Ledger {}

/// What a release should do with the record's reference count.
#[derive(Debug, PartialEq, Eq)]
pub enum Release {
    /// Drop one reference (the normal case).
    Drop,
    /// The process was swept: its references are gone already.
    Ignore,
}

/// A process: its unix pid and the kernel's pid version (the audit token's `pidversion`, K8c
/// review: a reused pid is another process even when a sweep was lost).
fn key(pid: u32, ver: u32, idx: u32) -> u128 {
    // pid 0 / index 0 are not used by Wine / msync; +1 keeps EMPTY free anyway
    ((ver as u128) << 64 | (pid as u128) << 32 | idx as u128).wrapping_add(1)
}

fn pid_of(k: u128) -> u32 {
    (k.wrapping_sub(1) >> 32) as u32
}

fn ver_of(k: u128) -> u32 {
    (k.wrapping_sub(1) >> 64) as u32
}

fn idx_of(k: u128) -> u32 {
    k.wrapping_sub(1) as u32
}

impl Ledger {
    pub const fn new() -> Ledger {
        Ledger {
            ents: core::ptr::null_mut(),
            cap: 0,
            used: 0,
            tombs: 0,
        }
    }

    fn map(cap: usize) -> *mut Ent {
        // SAFETY: a fresh anonymous mapping (zero = EMPTY entries).
        let p = unsafe {
            libc::mmap(
                core::ptr::null_mut(),
                cap * core::mem::size_of::<Ent>(),
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            )
        };
        if p == libc::MAP_FAILED {
            core::ptr::null_mut()
        } else {
            p.cast()
        }
    }

    fn slots(&self) -> &[Ent] {
        if self.ents.is_null() {
            return &[];
        }
        // SAFETY: `cap` entries mapped by `map`, owned by this ledger.
        unsafe { core::slice::from_raw_parts(self.ents, self.cap) }
    }

    fn slots_mut(&mut self) -> &mut [Ent] {
        if self.ents.is_null() {
            return &mut [];
        }
        // SAFETY: as `slots`, and `&mut self` makes this the only view.
        unsafe { core::slice::from_raw_parts_mut(self.ents, self.cap) }
    }

    fn hash(&self, k: u128) -> usize {
        let f = (k as u64) ^ ((k >> 64) as u64).rotate_left(29);
        (f.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 20) as usize & (self.cap - 1)
    }

    /// Grows (or rehashes away tombstones) when the table is 3/4 full. False: no memory.
    fn room(&mut self) -> bool {
        if self.cap != 0 && (self.used + self.tombs + 1) * 4 < self.cap * 3 {
            return true;
        }
        let cap = if self.cap == 0 {
            1 << 14
        } else if self.used * 2 < self.cap {
            self.cap
        } else {
            self.cap * 2
        };
        let ents = Self::map(cap);
        if ents.is_null() {
            return self.cap != 0 && self.used + self.tombs + 1 < self.cap;
        }
        let old = (self.ents, self.cap);
        self.ents = ents;
        self.cap = cap;
        self.used = 0;
        self.tombs = 0;
        if !old.0.is_null() {
            // SAFETY: the previous mapping, still owned here.
            let prev = unsafe { core::slice::from_raw_parts(old.0, old.1) };
            for e in prev {
                if e.key != EMPTY && e.key != TOMB {
                    let i = self.find_free(e.key);
                    self.slots_mut()[i] = *e;
                    self.used += 1;
                }
            }
            // SAFETY: unmapping the previous table, no longer referenced.
            unsafe { libc::munmap(old.0.cast(), old.1 * core::mem::size_of::<Ent>()) };
        }
        true
    }

    fn find(&self, k: u128) -> Option<usize> {
        if self.cap == 0 {
            return None;
        }
        let mut i = self.hash(k);
        let s = self.slots();
        for _ in 0..self.cap {
            match s[i].key {
                EMPTY => return None,
                x if x == k => return Some(i),
                _ => {}
            }
            i = (i + 1) & (self.cap - 1);
        }
        None
    }

    fn find_free(&self, k: u128) -> usize {
        let mut i = self.hash(k);
        let s = self.slots();
        loop {
            if s[i].key == EMPTY || s[i].key == TOMB {
                return i;
            }
            i = (i + 1) & (self.cap - 1);
        }
    }

    fn remove_at(&mut self, i: usize) {
        self.slots_mut()[i] = Ent {
            key: TOMB,
            count: 0,
        };
        self.used -= 1;
        self.tombs += 1;
    }

    fn get(&self, k: u128) -> i64 {
        self.find(k).map_or(0, |i| self.slots()[i].count)
    }

    /// Sets `k`'s count (0 removes it). False: no memory for a new entry.
    fn set(&mut self, k: u128, count: i64) -> bool {
        if let Some(i) = self.find(k) {
            if count == 0 {
                self.remove_at(i);
            } else {
                self.slots_mut()[i].count = count;
            }
            return true;
        }
        if count == 0 {
            return true;
        }
        if !self.room() {
            return false; // no memory: untracked (the reference leaks if the process dies, as before K8b)
        }
        let i = self.find_free(k);
        if self.slots()[i].key == TOMB {
            self.tombs -= 1;
        }
        self.slots_mut()[i] = Ent { key: k, count };
        self.used += 1;
        true
    }

    /// Adds `d` to (pid, ver, idx)'s count; an entry that reaches 0 goes. A change that would
    /// take a process past [`NEG_CAP`] entries below zero is not recorded.
    fn add(&mut self, pid: u32, ver: u32, idx: u32, d: i64) {
        let k = key(pid, ver, idx);
        let old = self.get(k);
        let new = old + d;
        let nk = key(pid, ver, NEG);
        let negs = self.get(nk);
        if old >= 0 && new < 0 {
            if negs >= NEG_CAP || !self.set(k, new) {
                return;
            }
            self.set(nk, negs + 1);
        } else {
            self.set(k, new);
            if old < 0 && new >= 0 {
                self.set(nk, (negs - 1).max(0));
            }
        }
    }

    /// The version swept last for `pid` (0: none).
    fn dead_ver(&self, pid: u32) -> u32 {
        self.get(key(pid, 0, DEAD)) as u32
    }

    pub fn grant(&mut self, pid: u32, ver: u32, idx: u32) {
        if self.dead_ver(pid) != 0 && self.dead_ver(pid) != ver {
            self.set(key(pid, 0, DEAD), 0); // the pid was reused by a new process
        }
        self.add(pid, ver, idx, 1);
    }

    pub fn release(&mut self, pid: u32, ver: u32, idx: u32) -> Release {
        if self.dead_ver(pid) == ver && ver != 0 {
            return Release::Ignore;
        }
        self.add(pid, ver, idx, -1);
        Release::Drop
    }

    /// The process (`pid`, `ver`) is gone: `f(index, count)` for every reference it still held;
    /// its entries go and it is marked swept.
    pub fn sweep(&mut self, pid: u32, ver: u32, mut f: impl FnMut(u32, u32)) {
        for i in 0..self.cap {
            let e = self.slots()[i];
            if e.key == EMPTY || e.key == TOMB || pid_of(e.key) != pid || ver_of(e.key) != ver {
                continue;
            }
            let idx = idx_of(e.key);
            if idx == DEAD {
                continue;
            }
            if e.count > 0 && idx != NEG {
                f(idx, e.count as u32);
            }
            self.remove_at(i);
        }
        if ver != 0 {
            self.set(key(pid, 0, DEAD), ver as i64);
        }
    }

    /// References held over all processes (for the stats line).
    pub fn held(&self) -> u64 {
        self.slots()
            .iter()
            .filter(|e| {
                e.key != EMPTY
                    && e.key != TOMB
                    && idx_of(e.key) != DEAD
                    && idx_of(e.key) != NEG
                    && e.count > 0
            })
            .map(|e| e.count as u64)
            .sum()
    }
}

impl Default for Ledger {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for Ledger {
    fn drop(&mut self) {
        if !self.ents.is_null() {
            // SAFETY: our own mapping.
            unsafe { libc::munmap(self.ents.cast(), self.cap * core::mem::size_of::<Ent>()) };
        }
    }
}

/// The pump's ledger. Only the msync pump thread calls the exports below (one owner), which is
/// what makes the `static mut`-like access sound; `OWNER` catches a second thread in debug runs.
struct Global(core::cell::UnsafeCell<Ledger>);
// SAFETY: one thread (the pump) uses it; see `with`.
unsafe impl Sync for Global {}
static LEDGER: Global = Global(core::cell::UnsafeCell::new(Ledger::new()));
/// grants, releases, ignored releases, sweeps, references dropped by sweeps
static COUNTS: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];
/// A spin flag around each use: a second thread (a caller bug) waits instead of racing.
static BUSY: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

fn with<R>(f: impl FnOnce(&mut Ledger) -> R) -> R {
    while BUSY.swap(true, Ordering::Acquire) {
        core::hint::spin_loop();
    }
    // SAFETY: BUSY gives this caller exclusive use.
    let r = f(unsafe { &mut *LEDGER.0.get() });
    BUSY.store(false, Ordering::Release);
    r
}

/// wineserver msync pump: the server granted process (`pid`, pid version `ver`) a reference to
/// record `idx`.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_msl_grant(pid: u32, ver: u32, idx: u32) {
    COUNTS[0].fetch_add(1, Ordering::Relaxed);
    with(|l| l.grant(pid, ver, idx));
}

/// wineserver msync pump: process (`pid`, `ver`, from its message's audit token) released a
/// reference to `idx`. 1 = drop it, 0 = ignore.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_msl_release(pid: u32, ver: u32, idx: u32) -> i32 {
    match with(|l| l.release(pid, ver, idx)) {
        Release::Drop => {
            COUNTS[1].fetch_add(1, Ordering::Relaxed);
            1
        }
        Release::Ignore => {
            COUNTS[2].fetch_add(1, Ordering::Relaxed);
            0
        }
    }
}

/// wineserver msync pump: process (`pid`, `ver`) is gone; `drop_ref(idx)` is called once per
/// reference it still held. Returns the number of references dropped.
///
/// # Safety
/// `drop_ref` is a valid function (it must not call back into the ledger).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_msl_sweep(
    pid: u32,
    ver: u32,
    drop_ref: Option<unsafe extern "C" fn(u32)>,
) -> u32 {
    let mut n = 0u32;
    with(|l| {
        l.sweep(pid, ver, |idx, c| {
            for _ in 0..c {
                if let Some(f) = drop_ref {
                    // SAFETY: the caller's contract (it does not call back into the ledger).
                    unsafe { f(idx) };
                }
                n += 1;
            }
        })
    });
    COUNTS[3].fetch_add(1, Ordering::Relaxed);
    COUNTS[4].fetch_add(n as u64, Ordering::Relaxed);
    n
}

/// Counters: [grants, releases, ignored releases, sweeps, swept references, held now].
///
/// # Safety
/// `out` points to 6 writable u64.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_msl_stats(out: *mut u64) {
    if out.is_null() {
        return;
    }
    let held = with(|l| l.held());
    for (i, c) in COUNTS.iter().enumerate() {
        // SAFETY: the caller's contract (6 slots).
        unsafe { *out.add(i) = c.load(Ordering::Relaxed) };
    }
    // SAFETY: as above.
    unsafe { *out.add(5) = held };
}

#[cfg(test)]
mod tests {
    use super::*;

    fn swept(l: &mut Ledger, pid: u32) -> Vec<(u32, u32)> {
        let mut v = Vec::new();
        l.sweep(pid, 1, |i, c| v.push((i, c)));
        v.sort_unstable();
        v
    }

    #[test]
    fn grant_release_nets_out() {
        let mut l = Ledger::new();
        l.grant(8, 1, 100);
        l.grant(8, 1, 100);
        assert_eq!(l.release(8, 1, 100), Release::Drop);
        assert_eq!(l.held(), 1);
        assert_eq!(l.release(8, 1, 100), Release::Drop);
        assert_eq!(l.held(), 0);
        assert_eq!(l.used, 0);
    }

    #[test]
    fn sweep_returns_what_is_left() {
        let mut l = Ledger::new();
        l.grant(8, 1, 100);
        l.grant(8, 1, 100);
        l.grant(8, 1, 7);
        l.grant(12, 1, 100);
        l.release(8, 1, 7);
        assert_eq!(swept(&mut l, 8), vec![(100, 2)]);
        assert_eq!(l.held(), 1, "another process's grant stays");
        assert!(swept(&mut l, 8).is_empty(), "a second sweep drops nothing");
    }

    #[test]
    fn release_before_grant_nets_out() {
        let mut l = Ledger::new();
        assert_eq!(l.release(8, 1, 5), Release::Drop);
        l.grant(8, 1, 5);
        assert!(swept(&mut l, 8).is_empty());
    }

    #[test]
    fn late_release_after_sweep_is_ignored_until_reuse() {
        let mut l = Ledger::new();
        l.grant(8, 1, 5);
        assert_eq!(swept(&mut l, 8), vec![(5, 1)]);
        assert_eq!(
            l.release(8, 1, 5),
            Release::Ignore,
            "the sweep dropped it already"
        );
        l.grant(8, 2, 6); // id reused by a new process (another pid version)
        assert_eq!(l.release(8, 2, 6), Release::Drop);
        assert!(swept(&mut l, 8).is_empty());
    }

    #[test]
    fn reused_pid_is_another_process() {
        // K8c review: the old process's sweep was lost (queue full); the new one with the same pid
        // neither inherits its references nor drops them with its own sweep
        let mut l = Ledger::new();
        l.grant(8, 1, 5);
        l.grant(8, 2, 5);
        l.grant(8, 2, 6);
        assert_eq!(l.release(8, 2, 5), Release::Drop);
        let mut v = Vec::new();
        l.sweep(8, 2, |i, c| v.push((i, c)));
        assert_eq!(v, vec![(6, 1)]);
        assert_eq!(l.held(), 1, "the old process's reference is its own");
        assert_eq!(
            l.release(8, 2, 6),
            Release::Ignore,
            "late release of the swept one"
        );
        assert_eq!(
            l.release(8, 1, 5),
            Release::Drop,
            "the old one is not marked swept"
        );
        assert_eq!(l.held(), 0);
    }

    #[test]
    fn negative_entries_are_capped_per_process() {
        // K8c review: releases without grants (a client sending made-up destroys) must not grow
        // the table without bound; they still drop (as without the ledger)
        let mut l = Ledger::new();
        for i in 1..=(NEG_CAP as u32 + 1000) {
            assert_eq!(l.release(9, 1, i), Release::Drop);
        }
        assert_eq!(
            l.used,
            NEG_CAP as usize + 1,
            "capped entries plus the counter"
        );
        l.release(10, 1, 1);
        assert_eq!(
            l.used,
            NEG_CAP as usize + 3,
            "another process has its own cap"
        );
        // a grant that nets an entry out frees room under the cap
        l.grant(9, 1, 1);
        l.release(9, 1, 999_999);
        assert_eq!(l.used, NEG_CAP as usize + 3);
        let mut n = 0;
        l.sweep(9, 1, |_, _| n += 1);
        assert_eq!(n, 0, "negative entries and the counter are not references");
        assert_eq!(l.used, 3, "the sweep removed them (the swept mark stays)");
    }

    #[test]
    fn negative_counts_are_not_swept() {
        let mut l = Ledger::new();
        l.release(8, 1, 5); // a release without a grant
        assert!(swept(&mut l, 8).is_empty());
    }

    #[test]
    fn grows_and_keeps_counts() {
        let mut l = Ledger::new();
        for p in 1..=40u32 {
            for i in 1..=1000u32 {
                l.grant(p * 4, 1, i);
            }
        }
        assert!(l.cap >= 40_000);
        assert_eq!(l.held(), 40_000);
        for i in 1..=1000u32 {
            l.release(4, 1, i);
        }
        let v = swept(&mut l, 8);
        assert_eq!(v.len(), 1000);
        assert_eq!(l.held(), 38_000);
        // churn: tombstones are rehashed away, the table does not grow for ever
        let cap = l.cap;
        for round in 0..50u32 {
            for i in 1..=1000u32 {
                l.grant(1000 + round * 4, 1, i);
            }
            swept(&mut l, 1000 + round * 4);
        }
        assert!(l.cap <= cap * 2);
        assert_eq!(l.held(), 38_000);
    }

    #[test]
    fn ffi_sweep_calls_back_per_reference() {
        static SEEN: AtomicU64 = AtomicU64::new(0);
        unsafe extern "C" fn drop_ref(idx: u32) {
            assert_eq!(idx, 77);
            SEEN.fetch_add(1, Ordering::Relaxed);
        }
        let pid = 0xfff0_0001;
        vmm_msl_grant(pid, 3, 77);
        vmm_msl_grant(pid, 3, 77);
        vmm_msl_grant(pid, 3, 77);
        assert_eq!(vmm_msl_release(pid, 3, 77), 1);
        // SAFETY: drop_ref is a plain function.
        assert_eq!(unsafe { vmm_msl_sweep(pid, 3, Some(drop_ref)) }, 2);
        assert_eq!(SEEN.load(Ordering::Relaxed), 2);
        assert_eq!(vmm_msl_release(pid, 3, 77), 0);
    }
}

// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! K5.4c: image files and their map addresses in shared memory (docs/designs/k5-sections.md §10).
//!
//! A relocatable DLL is placed at an address chosen once per file: every process mapping the
//! same file gets the same address, so relocated pages can be shared and a DLL mapped in
//! two processes lands at the same place, as on Windows. The server used to keep the free address
//! ranges and each file's address in its own memory (per image-mapping descriptor). A process
//! that creates an image section itself must know the address before it maps the image, so both
//! now live here, in the view-queue file (`views::IMAGES_OFF`), and processes allocate from them
//! under a lock the server shares.
//!
//! **Files.** One entry per image file (device, inode) while the server holds an image-mapping
//! descriptor for it (`fdlive`, a count) or a process created a section of it that the server
//! has not applied yet (`pending`, a count). It holds the file's map address (0: none assigned)
//! and a hash of the NT name the server's descriptor carries (a section of an already mapped file
//! reports the name of the first open that mapped it). The entry goes, and its address range is
//! freed, when both counts are 0.
//!
//! **Ranges.** Two lists of free address ranges (below and above 4 GiB), kept in descending order
//! of base. An allocation takes the first range large enough and returns its top part; a free
//! merges with its neighbours. Each image gets its size rounded to 64 KiB plus 64 KiB of gap.
//! (The same placement as the server's own allocator, so addresses stay what they were.)
//!
//! **Lock.** One word: the holder's Unix pid, 0 when free. Clients hold it with signals blocked
//! for a few hundred instructions. The lock is taken from its holder only when the holder's process
//! no longer exists (`kill(pid, 0)` fails with `ESRCH`; a stopped process is not dead), and the
//! table is then marked abandoned (`H_BROKEN`): the holder may have died half way through a change.
//! A client that cannot get the lock in time gives up (the request path runs). The server never
//! waits long and never takes a live holder's lock: after its limit it marks the table broken
//! without the lock. From a broken table on, no process creates sections itself (clients look again
//! after taking the lock), and the server stops reading the shared table: it continues on a private
//! copy, validated (entries with impossible states dropped from their probe runs, counts clamped)
//! and with its free ranges rebuilt from the initial ranges minus every file's address. A holder
//! that resumes later writes only into the shared table nobody reads any more.
//!
//! **Pending creations** are counted per creating process (two process slots per file); a process
//! that goes leaves no count behind (`vmm_img_proc_gone`). A creation of a file is refused while
//! two other processes have creations of it pending.
//!
//! Nothing read from the mapping is trusted beyond bounds: counts are clamped, entries checked.

use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

pub const RANGES: usize = 2048;
pub const FILES: usize = 8192;
const ENTRY: usize = 128;

const H_LOCK: usize = 0;
const H_MAGIC: usize = 8;
/// Set when the table cannot be trusted any more: processes stop creating sections.
const H_BROKEN: usize = 16;
const H_STATS: usize = 64;
pub mod stat {
    pub const ASSIGNED: usize = 0;
    pub const FREED: usize = 1;
    pub const LOCAL: usize = 2;
    pub const MISMATCH: usize = 3;
    pub const STEALS: usize = 4;
    pub const TIMEOUTS: usize = 5;
    pub const FULL: usize = 6;
    pub const FAILED: usize = 7;
    pub const N: usize = 8;
}
const R32: usize = 256;
const R64: usize = R32 + 8 + RANGES * 16;
const FILES_OFF: usize = (R64 + 8 + RANGES * 16 + 4095) & !4095;
/// Bytes of the area.
pub const SIZE: usize = (FILES_OFF + FILES * ENTRY + 0xfffff) & !0xfffff;

const MAGIC: u64 = u64::from_le_bytes(*b"VMMIMG02");

// entry fields
const E_STATE: usize = 0;
const E_FDLIVE: usize = 4;
const E_PENDING: usize = 8;
const E_DEV: usize = 16;
const E_INO: usize = 24;
const E_ADDR: usize = 32;
const E_ASIZE: usize = 40;
const E_HASH: usize = 48;
const E_HASH2: usize = 56;
/// Two (creator pid, pending creations) pairs; E_PENDING is their sum.
const E_PID0: usize = 64;
const E_CNT0: usize = 68;
const E_PID1: usize = 72;
const E_CNT1: usize = 76;
const EMPTY: u32 = 0;
const USED: u32 = 1;
const TOMB: u32 = 2;

/// 64 KiB: the map-address granularity and the gap left after each image.
pub const GRANULARITY: u64 = 0x10000;

/// The address-space size an image of `map_size` bytes takes (its size rounded to 64 KiB plus a
/// 64 KiB gap).
pub fn span(map_size: u64) -> u64 {
    ((map_size + GRANULARITY - 1) & !(GRANULARITY - 1)) + GRANULARITY
}

/// The images area of a views mapping.
#[derive(Clone, Copy)]
pub struct Area {
    pub base: *mut u8,
}

/// A held lock.
pub struct Held<'a> {
    a: &'a Area,
    me: u32,
}

impl Drop for Held<'_> {
    fn drop(&mut self) {
        let _ =
            self.a
                .a32(H_LOCK)
                .compare_exchange(self.me, 0, Ordering::Release, Ordering::Relaxed);
    }
}

fn alive(pid: u32) -> bool {
    // SAFETY: a signal-0 probe.
    unsafe { libc::kill(pid as libc::pid_t, 0) == 0 || crate::host::errno() != libc::ESRCH }
}

impl Area {
    fn a32(&self, off: usize) -> &AtomicU32 {
        debug_assert!(off + 4 <= SIZE && off.is_multiple_of(4));
        // SAFETY: inside the area, aligned; the mapping lives for the process.
        unsafe { &*self.base.add(off).cast::<AtomicU32>() }
    }
    fn a64(&self, off: usize) -> &AtomicU64 {
        debug_assert!(off + 8 <= SIZE && off.is_multiple_of(8));
        // SAFETY: as a32.
        unsafe { &*self.base.add(off).cast::<AtomicU64>() }
    }

    pub fn format(&self) {
        self.a64(H_MAGIC).store(MAGIC, Ordering::Release);
    }

    pub fn valid(&self) -> bool {
        self.a64(H_MAGIC).load(Ordering::Acquire) == MAGIC
    }

    pub fn broken(&self) -> bool {
        self.a32(H_BROKEN).load(Ordering::Acquire) != 0
    }

    pub fn set_broken(&self) {
        self.a32(H_BROKEN).store(1, Ordering::Release);
    }

    pub fn bump(&self, which: usize) {
        if which < stat::N {
            self.a64(H_STATS + which * 8)
                .fetch_add(1, Ordering::Relaxed);
        }
    }

    pub fn stat(&self, which: usize) -> u64 {
        self.a64(H_STATS + which * 8).load(Ordering::Relaxed)
    }

    /// Takes the lock as `me`. `server`: never gives up (takes it over after the limit and marks
    /// the table broken); a client returns None after the limit.
    pub fn lock(&self, me: u32, server: bool) -> Option<Held<'_>> {
        let l = self.a32(H_LOCK);
        let mut spins = 0u32;
        loop {
            let cur = l.load(Ordering::Relaxed);
            if cur == 0 {
                if l.compare_exchange_weak(0, me, Ordering::Acquire, Ordering::Relaxed)
                    .is_ok()
                {
                    return Some(Held { a: self, me });
                }
                continue;
            }
            spins += 1;
            if spins.is_multiple_of(128) && !alive(cur) {
                if l.compare_exchange(cur, me, Ordering::Acquire, Ordering::Relaxed)
                    .is_ok()
                {
                    // the holder may have died half way through a change: nothing in the table
                    // can be trusted for local creation any more
                    self.bump(stat::STEALS);
                    self.set_broken();
                    return Some(Held { a: self, me });
                }
                continue;
            }
            if spins >= 20_000 {
                // a live holder that does not let go (stopped in its critical section): never taken
                // from it. The server stops trusting the table (it moves to its own copy); a client
                // takes the request path.
                self.bump(stat::TIMEOUTS);
                if server {
                    self.set_broken();
                }
                return None;
            }
            if spins > 64 {
                // SAFETY: plain libc call.
                unsafe { libc::sched_yield() };
            } else {
                core::hint::spin_loop();
            }
        }
    }

    // ------------------------------------------------------------ ranges (lock held)

    fn rtable(base_or_wide: bool) -> usize {
        if base_or_wide { R64 } else { R32 }
    }

    fn rcount(&self, t: usize) -> usize {
        (self.a32(t).load(Ordering::Relaxed) as usize).min(RANGES)
    }

    fn rget(&self, t: usize, i: usize) -> (u64, u64) {
        let e = t + 8 + i * 16;
        (
            self.a64(e).load(Ordering::Relaxed),
            self.a64(e + 8).load(Ordering::Relaxed),
        )
    }

    fn rset(&self, t: usize, i: usize, base: u64, size: u64) {
        let e = t + 8 + i * 16;
        self.a64(e).store(base, Ordering::Relaxed);
        self.a64(e + 8).store(size, Ordering::Relaxed);
    }

    /// Allocates `size` bytes (already a [`span`]) from the low (`wide` false) or high table:
    /// the top of the first range that holds it. 0 when none does.
    pub fn alloc(&self, _h: &Held, wide: bool, size: u64) -> u64 {
        let t = Self::rtable(wide);
        for i in 0..self.rcount(t) {
            let (b, s) = self.rget(t, i);
            // forged values must not wrap: a range whose top overflows is skipped
            if s < size || b.checked_add(s).is_none() {
                continue;
            }
            self.rset(t, i, b, s - size);
            self.bump(stat::ASSIGNED);
            return b + (s - size);
        }
        0
    }

    /// Frees `[base, base + size)` into its table (high when `base` is above 4 GiB).
    pub fn free(&self, _h: &Held, base: u64, size: u64) {
        let t = Self::rtable(base >> 32 != 0);
        // forged values must not wrap: a range that does not fit in the address space is not freed
        let Some(end) = base.checked_add(size) else {
            return;
        };
        let n = self.rcount(t);
        let mut size = size;
        let mut i = 0;
        while i < n {
            let (b, s) = self.rget(t, i);
            if b > end {
                i += 1;
                continue;
            }
            let Some(top) = b.checked_add(s) else {
                return;
            };
            if top < base {
                break;
            }
            // touching or overlapping range i: grow it
            let mut nb = b;
            if b == end {
                if i + 1 < n {
                    let (b2, s2) = self.rget(t, i + 1);
                    if b2.checked_add(s2) == Some(base) {
                        // the freed block joins range i to range i + 1
                        let Some(joined) = size.checked_add(s).and_then(|v| v.checked_add(s2))
                        else {
                            return;
                        };
                        size = joined - s2;
                        nb = b2;
                        let s_lower = s2;
                        for k in i + 1..n - 1 {
                            let (bk, sk) = self.rget(t, k + 1);
                            self.rset(t, k, bk, sk);
                        }
                        self.a32(t).store((n - 1) as u32, Ordering::Relaxed);
                        self.rset(t, i, nb, s_lower + size);
                        self.bump(stat::FREED);
                        return;
                    }
                }
                nb = base;
            }
            let Some(grown) = s.checked_add(size) else {
                return;
            };
            self.rset(t, i, nb, grown);
            self.bump(stat::FREED);
            return;
        }
        if n >= RANGES {
            return; // no room: the range stays used (the server's own allocator did the same)
        }
        let mut k = n;
        while k > i {
            let (bk, sk) = self.rget(t, k - 1);
            self.rset(t, k, bk, sk);
            k -= 1;
        }
        self.rset(t, i, base, size);
        self.a32(t).store((n + 1) as u32, Ordering::Relaxed);
        self.bump(stat::FREED);
    }

    // ------------------------------------------------------------ files (lock held)

    fn entry(i: usize) -> usize {
        FILES_OFF + (i % FILES) * ENTRY
    }

    fn home(dev: u64, ino: u64) -> usize {
        let h = (dev ^ ino.rotate_left(17)).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        (h >> 40) as usize % FILES
    }

    /// The slot of (dev, ino), or None.
    pub fn find(&self, _h: &Held, dev: u64, ino: u64) -> Option<usize> {
        for i in (Self::home(dev, ino)..).take(FILES) {
            let e = Self::entry(i);
            match self.a32(e + E_STATE).load(Ordering::Relaxed) {
                EMPTY => return None,
                USED if self.a64(e + E_DEV).load(Ordering::Relaxed) == dev
                    && self.a64(e + E_INO).load(Ordering::Relaxed) == ino =>
                {
                    return Some(i % FILES);
                }
                _ => {}
            }
        }
        None
    }

    /// Inserts (dev, ino) (absent): a fresh entry. None when the table is full.
    fn insert(&self, _h: &Held, dev: u64, ino: u64, hash: (u64, u64)) -> Option<usize> {
        for i in (Self::home(dev, ino)..).take(FILES) {
            let e = Self::entry(i);
            let st = self.a32(e + E_STATE).load(Ordering::Relaxed);
            if st == EMPTY || st == TOMB {
                self.a32(e + E_FDLIVE).store(0, Ordering::Relaxed);
                self.a32(e + E_PENDING).store(0, Ordering::Relaxed);
                self.a64(e + E_DEV).store(dev, Ordering::Relaxed);
                self.a64(e + E_INO).store(ino, Ordering::Relaxed);
                self.a64(e + E_ADDR).store(0, Ordering::Relaxed);
                self.a64(e + E_ASIZE).store(0, Ordering::Relaxed);
                self.a64(e + E_HASH).store(hash.0, Ordering::Relaxed);
                self.a64(e + E_HASH2).store(hash.1, Ordering::Relaxed);
                for f in [E_PID0, E_CNT0, E_PID1, E_CNT1] {
                    self.a32(e + f).store(0, Ordering::Relaxed);
                }
                self.a32(e + E_STATE).store(USED, Ordering::Relaxed);
                return Some(i % FILES);
            }
        }
        self.bump(stat::FULL);
        None
    }

    /// Removes slot `i` (its range freed when it has one).
    fn remove(&self, h: &Held, i: usize) {
        let e = Self::entry(i);
        let addr = self.a64(e + E_ADDR).load(Ordering::Relaxed);
        let asize = self.a64(e + E_ASIZE).load(Ordering::Relaxed);
        if addr != 0 && asize != 0 {
            self.free(h, addr, asize);
        }
        // an empty next slot ends every probe run through here: empty, not a tombstone
        let next = Self::entry(i + 1);
        let st = if self.a32(next + E_STATE).load(Ordering::Relaxed) == EMPTY {
            EMPTY
        } else {
            TOMB
        };
        self.a32(e + E_STATE).store(st, Ordering::Relaxed);
    }

    fn get32(&self, i: usize, f: usize) -> u32 {
        self.a32(Self::entry(i) + f).load(Ordering::Relaxed)
    }
    fn set32(&self, i: usize, f: usize, v: u32) {
        self.a32(Self::entry(i) + f).store(v, Ordering::Relaxed);
    }
    fn get64(&self, i: usize, f: usize) -> u64 {
        self.a64(Self::entry(i) + f).load(Ordering::Relaxed)
    }
    fn set64(&self, i: usize, f: usize, v: u64) {
        self.a64(Self::entry(i) + f).store(v, Ordering::Relaxed);
    }

    /// Drops the entry when nothing holds it any more.
    fn settle(&self, h: &Held, i: usize) {
        if self.get32(i, E_FDLIVE) == 0 && self.get32(i, E_PENDING) == 0 {
            self.remove(h, i);
        }
    }

    // ------------------------------------------------------------ server operations

    /// The server made an image-mapping descriptor for (dev, ino) whose NT name hashes to `hash`.
    /// Returns the file's map address and span (0, 0: none assigned yet); `(0, NOT_SHARED)` when
    /// the descriptor must not use the entry: only creations of processes hold it and they named
    /// the file otherwise (their answers carry that name; the descriptor keeps no shared address).
    pub fn server_fd_new(&self, h: &Held, dev: u64, ino: u64, hash: (u64, u64)) -> (u64, u64) {
        let i = match self.find(h, dev, ino) {
            Some(i)
                if self.get32(i, E_FDLIVE) == 0
                    && self.get32(i, E_PENDING) != 0
                    && (self.get64(i, E_HASH), self.get64(i, E_HASH2)) != hash =>
            {
                return (0, NOT_SHARED);
            }
            Some(i) => i,
            None => match self.insert(h, dev, ino, hash) {
                Some(i) => i,
                None => {
                    // a descriptor the table does not know: processes must stop deciding alone
                    self.set_broken();
                    return (0, 0);
                }
            },
        };
        if self.get32(i, E_FDLIVE) == 0 && self.get32(i, E_PENDING) == 0 {
            self.set64(i, E_HASH, hash.0);
            self.set64(i, E_HASH2, hash.1);
        }
        self.set32(i, E_FDLIVE, self.get32(i, E_FDLIVE).saturating_add(1));
        (self.get64(i, E_ADDR), self.get64(i, E_ASIZE))
    }

    /// The map address of (dev, ino) (assigned now from the `wide` table when it has none):
    /// (address, span), (0, 0) when no range holds `size`.
    pub fn server_assign(&self, h: &Held, dev: u64, ino: u64, wide: bool, size: u64) -> (u64, u64) {
        let Some(i) = self.find(h, dev, ino) else {
            return (0, 0);
        };
        let a = self.get64(i, E_ADDR);
        if a != 0 {
            return (a, self.get64(i, E_ASIZE));
        }
        let a = self.alloc(h, wide, size);
        if a != 0 {
            self.set64(i, E_ADDR, a);
            self.set64(i, E_ASIZE, size);
            return (a, size);
        }
        (0, 0)
    }

    /// The server destroyed an image-mapping descriptor of (dev, ino) whose map address was
    /// `addr` (span `asize`).
    pub fn server_fd_gone(&self, h: &Held, dev: u64, ino: u64, addr: u64, asize: u64) {
        match self.find(h, dev, ino) {
            Some(i) if self.get32(i, E_FDLIVE) > 0 => {
                self.set32(i, E_FDLIVE, self.get32(i, E_FDLIVE) - 1);
                self.settle(h, i);
            }
            _ => {
                // not ours (the table was full when it was made): its range as the server had it
                if addr != 0 && asize != 0 {
                    self.free(h, addr, asize);
                }
            }
        }
    }

    /// A creation of process `pid` counted on slot `i` was applied or dropped: the inode it named
    /// (`dev`: the device when the server knows it, `ANY_DEV` for a dropped record) must be the
    /// slot's, and the process must have a pending creation there.
    pub fn server_pending_done(&self, h: &Held, i: usize, dev: u64, ino: u64, pid: u32) {
        if i >= FILES
            || self.get32(i, E_STATE) != USED
            || self.get64(i, E_INO) != ino
            || (dev != ANY_DEV && self.get64(i, E_DEV) != dev)
        {
            return;
        }
        self.uncount(h, i, pid);
    }

    /// Takes one pending creation of `pid` off slot `i` (none: nothing changes).
    fn uncount(&self, h: &Held, i: usize, pid: u32) {
        for (fp, fc) in [(E_PID0, E_CNT0), (E_PID1, E_CNT1)] {
            let c = self.get32(i, fc);
            if pid != 0 && self.get32(i, fp) == pid && c > 0 {
                self.set32(i, fc, c - 1);
                if c == 1 {
                    self.set32(i, fp, 0);
                }
                self.set32(i, E_PENDING, self.get32(i, E_PENDING).saturating_sub(1));
                self.settle(h, i);
                return;
            }
        }
    }

    /// Process `pid` is gone: its pending creations no longer hold any file.
    pub fn server_proc_gone(&self, h: &Held, pid: u32) {
        if pid == 0 {
            return;
        }
        for i in 0..FILES {
            if self.get32(i, E_STATE) != USED {
                continue;
            }
            for (fp, fc) in [(E_PID0, E_CNT0), (E_PID1, E_CNT1)] {
                if self.get32(i, fp) == pid {
                    let c = self.get32(i, fc);
                    self.set32(i, fp, 0);
                    self.set32(i, fc, 0);
                    self.set32(i, E_PENDING, self.get32(i, E_PENDING).saturating_sub(c));
                }
            }
            if self.get32(i, E_STATE) == USED {
                self.settle(h, i);
            }
        }
    }

    // ------------------------------------------------------------ the server's own copy

    /// Removes `[base, base + size)` from the free ranges when one range holds it whole.
    fn carve(&self, _h: &Held, base: u64, size: u64) -> bool {
        let t = Self::rtable(base >> 32 != 0);
        let n = self.rcount(t);
        for i in 0..n {
            let (b, s) = self.rget(t, i);
            let (Some(end), Some(top)) = (base.checked_add(size), b.checked_add(s)) else {
                continue;
            };
            if base < b || end > top {
                continue;
            }
            let upper = (base + size, b + s - (base + size));
            let lower = (b, base - b);
            match (upper.1 != 0, lower.1 != 0) {
                (true, true) => {
                    if n >= RANGES {
                        return false;
                    }
                    for k in (i + 1..n).rev() {
                        let (bk, sk) = self.rget(t, k);
                        self.rset(t, k + 1, bk, sk);
                    }
                    self.rset(t, i, upper.0, upper.1);
                    self.rset(t, i + 1, lower.0, lower.1);
                    self.a32(t).store((n + 1) as u32, Ordering::Relaxed);
                }
                (true, false) => self.rset(t, i, upper.0, upper.1),
                (false, true) => self.rset(t, i, lower.0, lower.1),
                (false, false) => {
                    for k in i..n - 1 {
                        let (bk, sk) = self.rget(t, k + 1);
                        self.rset(t, k, bk, sk);
                    }
                    self.a32(t).store((n - 1) as u32, Ordering::Relaxed);
                }
            }
            return true;
        }
        false
    }

    /// Makes a copy of a table that may have been changed half way consistent: entries in no known
    /// state become tombstones (probe runs stay whole), counts are clamped to the sum of the
    /// process pairs, process pairs with a count and no pid are cleared.
    pub fn validate(&self, _h: &Held) {
        for i in 0..FILES {
            let st = self.get32(i, E_STATE);
            if st != EMPTY && st != USED && st != TOMB {
                self.set32(i, E_STATE, TOMB);
                continue;
            }
            if st != USED {
                continue;
            }
            let mut sum = 0u32;
            for (fp, fc) in [(E_PID0, E_CNT0), (E_PID1, E_CNT1)] {
                if self.get32(i, fp) == 0 {
                    self.set32(i, fc, 0);
                }
                sum = sum.saturating_add(self.get32(i, fc));
            }
            self.set32(i, E_PENDING, sum);
            if self.get64(i, E_ASIZE) == 0 || self.get64(i, E_ADDR) == 0 {
                self.set64(i, E_ADDR, 0);
                self.set64(i, E_ASIZE, 0);
            }
        }
    }

    /// Rebuilds the free ranges: `initial` minus every file's address range. A file's range that is
    /// not wholly inside what is still free (outside the initial ranges, or overlapping another
    /// file's) is dropped from that file: the file gets a new address when it next needs one.
    pub fn rebuild_ranges(&self, h: &Held, initial: &[(u64, u64)]) {
        self.a32(R32).store(0, Ordering::Relaxed);
        self.a32(R64).store(0, Ordering::Relaxed);
        for &(b, s) in initial {
            if s != 0 {
                self.free(h, b, s);
            }
        }
        // in ascending address order (each carve then works at the low end of a range, so the
        // number of ranges stays small and a legitimate address is not dropped for want of room);
        // a quadratic scan, run once when the server leaves the shared table
        let mut last: Option<(u64, usize)> = None;
        loop {
            let mut next: Option<(u64, usize)> = None;
            for i in 0..FILES {
                let a = self.get64(i, E_ADDR);
                if self.get32(i, E_STATE) != USED || a == 0 || self.get64(i, E_ASIZE) == 0 {
                    continue;
                }
                if last.is_some_and(|l| (a, i) <= l) {
                    continue;
                }
                if next.is_none_or(|n| (a, i) < n) {
                    next = Some((a, i));
                }
            }
            let Some((a, i)) = next else { break };
            last = next;
            if !self.carve(h, a, self.get64(i, E_ASIZE)) {
                self.set64(i, E_ADDR, 0);
                self.set64(i, E_ASIZE, 0);
            }
        }
    }

    // ------------------------------------------------------------ client operations

    /// A process creates a section of (dev, ino) whose NT name hashes to `hash`. When the file is
    /// known with another name, None (the server's answer would carry that name). `need`:
    /// (`wide`, span) when the section needs a map address now. Counts the creation as pending
    /// and returns (slot, address, span).
    pub fn client_create(
        &self,
        h: &Held,
        dev: u64,
        ino: u64,
        hash: (u64, u64),
        need: Option<(bool, u64)>,
        pid: u32,
    ) -> Option<(usize, u64, u64)> {
        let i = match self.find(h, dev, ino) {
            Some(i) => {
                if (self.get64(i, E_HASH), self.get64(i, E_HASH2)) != hash {
                    return None;
                }
                i
            }
            None => self.insert(h, dev, ino, hash)?,
        };
        // this process's count: its own pair, else a free one (none free: the request path)
        let pair = [(E_PID0, E_CNT0), (E_PID1, E_CNT1)]
            .into_iter()
            .find(|&(fp, _)| self.get32(i, fp) == pid)
            .or_else(|| {
                [(E_PID0, E_CNT0), (E_PID1, E_CNT1)]
                    .into_iter()
                    .find(|&(_, fc)| self.get32(i, fc) == 0)
            });
        let Some((fp, fc)) = pair.filter(|_| pid != 0) else {
            self.settle(h, i);
            return None;
        };
        if let Some((wide, size)) = need
            && self.get64(i, E_ADDR) == 0
        {
            let a = self.alloc(h, wide, size);
            if a != 0 {
                self.set64(i, E_ADDR, a);
                self.set64(i, E_ASIZE, size);
            }
        }
        self.set32(i, fp, pid);
        self.set32(i, fc, self.get32(i, fc).saturating_add(1));
        self.set32(i, E_PENDING, self.get32(i, E_PENDING).saturating_add(1));
        self.bump(stat::LOCAL);
        Some((i, self.get64(i, E_ADDR), self.get64(i, E_ASIZE)))
    }

    /// Undoes [`Area::client_create`] of process `pid` (the creation did not happen).
    pub fn client_undo(&self, h: &Held, i: usize, pid: u32) {
        if i < FILES && self.get32(i, E_STATE) == USED {
            self.uncount(h, i, pid);
        }
    }

    /// Verify mode: what [`Area::client_create`] would find, without changing anything: None
    /// when the file is known with another name; Some(address) otherwise (0: none yet).
    pub fn client_peek(&self, h: &Held, dev: u64, ino: u64, hash: (u64, u64)) -> Option<u64> {
        match self.find(h, dev, ino) {
            Some(i) if (self.get64(i, E_HASH), self.get64(i, E_HASH2)) != hash => None,
            Some(i) => Some(self.get64(i, E_ADDR)),
            None => Some(0),
        }
    }
}

/// A 128-bit hash of an NT name (UTF-16 bytes): two independent 64-bit FNV-1a variants.
pub fn name_hash(name: &[u8]) -> (u64, u64) {
    let mut a: u64 = 0xcbf2_9ce4_8422_2325;
    let mut b: u64 = 0x84222325_cbf29ce4;
    for &c in name {
        a = (a ^ c as u64).wrapping_mul(0x0000_0100_0000_01b3);
        b = (b ^ c as u64)
            .wrapping_mul(0x9e37_79b9_7f4a_7c15)
            .rotate_left(29);
    }
    (a ^ name.len() as u64, b.wrapping_add(name.len() as u64) | 1)
}

// ---------------------------------------------------------------- wineserver side (mapping.c, fd.c)

/// `(0, NOT_SHARED)` from [`Area::server_fd_new`]: the descriptor keeps out of the table.
pub const NOT_SHARED: u64 = u64::MAX;
/// The device of a dropped record's file is not known.
pub const ANY_DEV: u64 = u64::MAX;

/// The server's private copy of the table once the shared one is broken (no process uses it).
static PRIVATE: core::sync::atomic::AtomicPtr<u8> =
    core::sync::atomic::AtomicPtr::new(core::ptr::null_mut());
/// The free ranges the server started with (frees before the first descriptor).
static INITIAL: [AtomicU64; 32] = [const { AtomicU64::new(0) }; 32];
static INITIAL_N: AtomicU32 = AtomicU32::new(0);
static STARTED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// Decided once when the server made the file (`server_started`): whether the shared table is in
/// use. Never re-read from the mapping, which processes can write.
static ACTIVE: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// The server formatted the table (views init): map addresses live in it from now on.
pub fn server_started() {
    ACTIVE.store(true, Ordering::Release);
}

/// The table the server works on: the shared one while it can be trusted, then its own copy
/// (made once: the shared table copied, its lock and broken mark cleared, the free ranges rebuilt
/// from the initial ranges minus every file's address).
fn server_area() -> Option<Area> {
    let p = PRIVATE.load(Ordering::Acquire);
    if !p.is_null() {
        return Some(Area { base: p });
    }
    if !ACTIVE.load(Ordering::Acquire) {
        return None;
    }
    let base = super::views::server_base()?;
    let a = Area {
        // SAFETY: the area lies inside the server's mapping of USED bytes.
        base: unsafe { base.add(super::views::IMAGES_OFF) },
    };
    // a magic a process overwrote is a broken table too
    if a.valid() && !a.broken() {
        return Some(a);
    }
    // the shared table stays broken for the processes too (one that wrote the magic back must not
    // make the others create sections themselves again)
    a.set_broken();
    // SAFETY: an anonymous private mapping of the area's size, then a copy of the shared one.
    let p = unsafe {
        let m = libc::mmap(
            core::ptr::null_mut(),
            SIZE,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        );
        if m == libc::MAP_FAILED {
            return Some(a);
        }
        core::ptr::copy_nonoverlapping(a.base, m.cast::<u8>(), SIZE);
        m.cast::<u8>()
    };
    let own = Area { base: p };
    own.a32(H_LOCK).store(0, Ordering::Relaxed);
    own.a32(H_BROKEN).store(0, Ordering::Relaxed);
    own.format();
    let n = (INITIAL_N.load(Ordering::Relaxed) as usize).min(INITIAL.len() / 2);
    let mut init = [(0u64, 0u64); 16];
    for (k, r) in init.iter_mut().enumerate().take(n) {
        *r = (
            INITIAL[2 * k].load(Ordering::Relaxed),
            INITIAL[2 * k + 1].load(Ordering::Relaxed),
        );
    }
    if let Some(h) = own.lock(my_pid(), true) {
        own.validate(&h);
        own.rebuild_ranges(&h, &init[..n]);
    }
    PRIVATE.store(p, Ordering::Release);
    Some(own)
}

/// Runs `f` on the server's table with its lock held: the shared table, or (when the lock could
/// not be had: the table is now broken) the private copy.
fn server_locked<R>(f: impl Fn(&Area, &Held) -> R) -> Option<R> {
    for _ in 0..2 {
        let a = server_area()?;
        if let Some(h) = a.lock(my_pid(), true) {
            return Some(f(&a, &h));
        }
    }
    None
}

fn my_pid() -> u32 {
    // SAFETY: plain libc call.
    unsafe { libc::getpid() as u32 }
}

/// 1 when map addresses live in the shared table (the server then calls the `vmm_img_*`
/// functions instead of keeping its own ranges).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_img_active() -> i32 {
    ACTIVE.load(Ordering::Acquire) as i32
}

/// Frees a range (also the initial free ranges at start).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_img_free(base: u64, size: u64) {
    if !STARTED.load(Ordering::Relaxed) {
        let n = INITIAL_N.load(Ordering::Relaxed) as usize;
        if n < INITIAL.len() / 2 {
            INITIAL[2 * n].store(base, Ordering::Relaxed);
            INITIAL[2 * n + 1].store(size, Ordering::Relaxed);
            INITIAL_N.store(n as u32 + 1, Ordering::Relaxed);
        }
    }
    server_locked(|a, h| a.free(h, base, size));
}

/// An image-mapping descriptor for (dev, ino) with NT name `name` (`len` bytes) was made.
/// Returns its map address (0: none) and stores its span in `*asize` (`NOT_SHARED`: the
/// descriptor must keep out of the table, see [`Area::server_fd_new`]).
///
/// # Safety
/// `name` points to `len` readable bytes (or is NULL with `len` 0); `asize` is writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_img_fd_new(
    dev: u64,
    ino: u64,
    name: *const u8,
    len: u32,
    asize: *mut u64,
) -> u64 {
    // SAFETY: caller contract.
    unsafe { *asize = 0 };
    let n = if name.is_null() {
        &[][..]
    } else {
        // SAFETY: caller contract.
        unsafe { core::slice::from_raw_parts(name, len as usize) }
    };
    STARTED.store(true, Ordering::Relaxed);
    let hash = name_hash(n);
    let Some((addr, s)) = server_locked(|a, h| a.server_fd_new(h, dev, ino, hash)) else {
        return 0;
    };
    // SAFETY: caller contract.
    unsafe { *asize = s };
    addr
}

/// The map address of (dev, ino), assigned now when it has none (`size`: the image's map size,
/// `wide`: from the high table). Stores the span in `*asize`; 0 when no range holds it.
///
/// # Safety
/// `asize` is writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_img_assign(
    dev: u64,
    ino: u64,
    wide: i32,
    size: u64,
    asize: *mut u64,
) -> u64 {
    // SAFETY: caller contract.
    unsafe { *asize = 0 };
    let Some((addr, s)) = server_locked(|a, h| a.server_assign(h, dev, ino, wide != 0, span(size)))
    else {
        return 0;
    };
    // SAFETY: caller contract.
    unsafe { *asize = s };
    addr
}

/// The map address a process gave (dev, ino) while the server's descriptor had none (the
/// descriptor adopts it). Stores the span in `*asize`; 0 when there is none.
///
/// # Safety
/// `asize` is writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_img_addr(dev: u64, ino: u64, asize: *mut u64) -> u64 {
    // SAFETY: caller contract.
    unsafe { *asize = 0 };
    let Some(Some((addr, s))) = server_locked(|a, h| {
        a.find(h, dev, ino)
            .map(|i| (a.get64(i, E_ADDR), a.get64(i, E_ASIZE)))
    }) else {
        return 0;
    };
    // SAFETY: caller contract.
    unsafe { *asize = s };
    addr
}

/// An image-mapping descriptor for (dev, ino) with map address `addr` (span `asize`) is gone.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_img_fd_gone(dev: u64, ino: u64, addr: u64, asize: u64) {
    server_locked(|a, h| a.server_fd_gone(h, dev, ino, addr, asize));
}

/// A queued creation of process `pid` counted on image slot `slot` was applied (`dev`, `ino`: its
/// file; `dev` `ANY_DEV` when not known).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_img_create_done(slot: u64, dev: u64, ino: u64, pid: u32) {
    server_locked(|a, h| a.server_pending_done(h, slot as usize, dev, ino, pid));
}

/// Process `pid` is gone (its handle table went): its pending creations hold no file any more.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_img_proc_gone(pid: u32) {
    server_locked(|a, h| a.server_proc_gone(h, pid));
}

/// Counts a mismatch between a process's own answer for a section it created and the server's.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_img_mismatch() {
    if let Some(a) = server_area() {
        a.bump(stat::MISMATCH);
    }
}

/// Counts a process's creation the server could not apply.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_img_failed() {
    if let Some(a) = server_area() {
        a.bump(stat::FAILED);
    }
}

/// A queued op 4 record dropped with its process's ring.
///
/// Nothing is released here: the pid in a record is the process's word, and its counts go with the
/// process (`vmm_img_proc_gone` with the pid the process reported at its init, right after its records are
/// dropped).
pub fn server_create_dropped(_rec: &super::views::Rec) {}

/// An op 4 record's image slot and creating process (`start`).
pub fn rec_slot_pid(rec: &super::views::Rec) -> (u64, u32) {
    (rec.start & 0xffff_ffff, (rec.start >> 32) as u32)
}

/// An op 4 record's inode (`pad[5]` high, `pad[6]` low).
pub fn rec_ino(rec: &super::views::Rec) -> u64 {
    (rec.pad[5] as u64) << 32 | rec.pad[6] as u64
}

// ---------------------------------------------------------------- client side

/// This process's view of the area (None: no view queue, or the table is broken).
pub fn client_area() -> Option<Area> {
    let base = super::views::client_base()?;
    let a = Area {
        // SAFETY: the area lies inside the client's mapping of USED bytes.
        base: unsafe { base.add(super::views::IMAGES_OFF) },
    };
    (a.valid() && !a.broken()).then_some(a)
}

/// Runs `f` with the lock held and every signal blocked (a thread suspended or interrupted while
/// it holds the lock would stall every other process's creation). None: the lock was not had.
pub fn client_locked<R>(a: &Area, f: impl FnOnce(&Held) -> R) -> Option<R> {
    // SAFETY: plain sigset/pthread calls on local buffers.
    unsafe {
        let mut all: libc::sigset_t = core::mem::zeroed();
        let mut old: libc::sigset_t = core::mem::zeroed();
        libc::sigfillset(&mut all);
        libc::pthread_sigmask(libc::SIG_BLOCK, &all, &mut old);
        // a table broken while this process waited for the lock is not used
        let r = a
            .lock(my_pid(), false)
            .and_then(|h| (!a.broken()).then(|| f(&h)));
        libc::pthread_sigmask(libc::SIG_SETMASK, &old, core::ptr::null_mut());
        r
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    extern crate std;
    use std::vec::Vec;

    fn area() -> (Vec<u64>, Area) {
        let mut v = std::vec![0u64; SIZE / 8];
        let a = Area {
            base: v.as_mut_ptr().cast(),
        };
        a.format();
        (v, a)
    }

    /// The reference behaviour: a free list in descending order of base; allocation takes the
    /// top of the first range that holds the size; a free merges with touching neighbours.
    #[derive(Default)]
    struct Model(Vec<(u64, u64)>);
    impl Model {
        fn alloc(&mut self, size: u64) -> u64 {
            for r in self.0.iter_mut() {
                if r.1 >= size {
                    r.1 -= size;
                    return r.0 + r.1;
                }
            }
            0
        }
        fn free(&mut self, base: u64, mut size: u64) {
            let end = base + size;
            let mut i = 0;
            while i < self.0.len() {
                let (b, s) = self.0[i];
                if b > end {
                    i += 1;
                    continue;
                }
                if b + s < base {
                    break;
                }
                if b == end {
                    if i + 1 < self.0.len() && self.0[i + 1].0 + self.0[i + 1].1 == base {
                        size += s;
                        let lower = self.0.remove(i + 1);
                        self.0[i] = (lower.0, lower.1 + size);
                        return;
                    }
                    self.0[i].0 = base;
                }
                self.0[i].1 += size;
                return;
            }
            self.0.insert(i, (base, size));
        }
    }

    fn ranges(a: &Area, wide: bool) -> Vec<(u64, u64)> {
        let t = Area::rtable(wide);
        (0..a.rcount(t)).map(|i| a.rget(t, i)).collect()
    }

    #[test]
    fn allocator_matches_the_reference() {
        let (_v, a) = area();
        let h = a.lock(1, true).unwrap();
        let mut m = Model::default();
        a.free(&h, 0x6000_0000, 0x1c00_0000);
        m.free(0x6000_0000, 0x1c00_0000);
        let mut live: Vec<(u64, u64)> = Vec::new();
        let mut seed = 0x1234_5678u64;
        let mut rnd = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for step in 0..20_000 {
            if live.is_empty() || rnd() % 3 != 0 {
                let size = span(rnd() % 0x40_0000 + 0x1000);
                let x = a.alloc(&h, false, size);
                assert_eq!(x, m.alloc(size), "step {step}");
                if x != 0 {
                    live.push((x, size));
                }
            } else {
                let k = (rnd() % live.len() as u64) as usize;
                let (b, s) = live.swap_remove(k);
                a.free(&h, b, s);
                m.free(b, s);
            }
            assert_eq!(ranges(&a, false), m.0, "step {step}");
        }
        for (b, s) in live.drain(..) {
            a.free(&h, b, s);
            m.free(b, s);
        }
        assert_eq!(ranges(&a, false), std::vec![(0x6000_0000, 0x1c00_0000)]);
        assert!(ranges(&a, true).is_empty());
    }

    #[test]
    fn files_share_one_address_and_go_with_their_last_holder() {
        let (_v, a) = area();
        let h = a.lock(1, true).unwrap();
        a.free(&h, 0x6000_0000_0000, 0x1000_0000_0000);
        let n1 = name_hash(b"\\??\\C:\\windows\\system32\\k.dll");
        let n2 = name_hash(b"\\??\\C:\\WINDOWS\\system32\\k.dll");
        assert_ne!(n1, n2);
        // a process creates first: pending, address from the high table
        let (slot, addr, s) = a
            .client_create(&h, 1, 77, n1, Some((true, span(0x5000))), 500)
            .unwrap();
        assert_eq!(s, 0x20000);
        assert_eq!(addr, 0x6000_0000_0000 + 0x1000_0000_0000 - 0x20000);
        // another process with another name for the same file must ask the server
        assert!(a.client_create(&h, 1, 77, n2, None, 501).is_none());
        assert_eq!(a.client_peek(&h, 1, 77, n1), Some(addr));
        // the server applies it: its descriptor adopts the address
        assert_eq!(a.server_fd_new(&h, 1, 77, n1), (addr, s));
        a.server_pending_done(&h, slot, 1, 77, 500);
        // the server's own path finds it
        assert_eq!(a.server_assign(&h, 1, 77, true, span(0x5000)), (addr, s));
        // a later process: same address, no new range
        let (slot2, addr2, _) = a
            .client_create(&h, 1, 77, n1, Some((true, span(0x5000))), 502)
            .unwrap();
        assert_eq!((slot2, addr2), (slot, addr));
        // the descriptor goes while that creation is pending: the entry and its range stay
        a.server_fd_gone(&h, 1, 77, addr, s);
        assert_eq!(a.find(&h, 1, 77), Some(slot));
        assert_eq!(
            ranges(&a, true),
            std::vec![(0x6000_0000_0000, 0x1000_0000_0000 - 0x20000)]
        );
        // a wrong inode, device or process does nothing; the right one releases everything
        a.server_pending_done(&h, slot, 1, 78, 502);
        a.server_pending_done(&h, slot, 1, 77 | 1 << 40, 502);
        a.server_pending_done(&h, slot, 2, 77, 502);
        a.server_pending_done(&h, slot, ANY_DEV, 77, 503);
        assert_eq!(a.find(&h, 1, 77), Some(slot));
        a.server_pending_done(&h, slot, ANY_DEV, 77, 502);
        assert_eq!(a.find(&h, 1, 77), None);
        assert_eq!(
            ranges(&a, true),
            std::vec![(0x6000_0000_0000, 0x1000_0000_0000)]
        );
        // an EXE: no address; undo of a creation that did not happen
        let (s3, a3, _) = a.client_create(&h, 2, 5, n1, None, 500).unwrap();
        assert_eq!(a3, 0);
        a.client_undo(&h, s3, 501);
        assert_eq!(
            a.find(&h, 2, 5),
            Some(s3),
            "another process's undo does nothing"
        );
        a.client_undo(&h, s3, 500);
        assert_eq!(a.find(&h, 2, 5), None);
    }

    #[test]
    fn probing_survives_removals() {
        let (_v, a) = area();
        let h = a.lock(1, true).unwrap();
        let n = name_hash(b"x");
        for ino in 0..3000u64 {
            a.server_fd_new(&h, 9, ino, n);
        }
        for ino in (0..3000u64).step_by(2) {
            a.server_fd_gone(&h, 9, ino, 0, 0);
        }
        for ino in 0..3000u64 {
            assert_eq!(a.find(&h, 9, ino).is_some(), ino % 2 == 1, "ino {ino}");
        }
        for ino in 3000..4000u64 {
            a.server_fd_new(&h, 9, ino, n);
        }
        for ino in 0..4000u64 {
            assert_eq!(
                a.find(&h, 9, ino).is_some(),
                ino % 2 == 1 || ino >= 3000,
                "ino {ino}"
            );
        }
    }

    #[test]
    fn the_lock_passes_from_a_dead_holder_and_clients_give_up() {
        let (_v, a) = area();
        // a pid that does not exist: taken over, and the table is no longer trusted (the holder
        // may have died half way through a change)
        a.a32(H_LOCK).store(0x7fff_fff0, Ordering::Relaxed);
        let h = a.lock(my_pid(), false).unwrap();
        assert_eq!(a.stat(stat::STEALS), 1);
        assert!(a.broken(), "a steal marks the table broken");
        drop(h);
        assert_eq!(a.a32(H_LOCK).load(Ordering::Relaxed), 0);
        // clients that get the lock afterwards do not use the table
        assert!(client_locked(&a, |_| ()).is_none());
        // a live holder (launchd, as another owner value): a client gives up; the server does not
        // take the lock from it either, it marks the table broken (and moves to its own copy)
        let (_w, b) = area();
        b.a32(H_LOCK).store(1, Ordering::Relaxed);
        assert!(b.lock(my_pid(), false).is_none());
        assert!(!b.broken());
        assert!(b.lock(my_pid(), true).is_none());
        assert!(b.broken());
        assert_eq!(
            b.a32(H_LOCK).load(Ordering::Relaxed),
            1,
            "still the live holder's"
        );
    }

    #[test]
    fn rebuilt_ranges_are_the_initial_ones_minus_every_file() {
        let (_v, a) = area();
        let h = a.lock(1, true).unwrap();
        let init = [
            (0x6000_0000u64, 0x1000_0000u64),
            (0x7000_0000_0000, 0x1_0000_0000),
        ];
        for &(b, s) in &init {
            a.free(&h, b, s);
        }
        let n = name_hash(b"x");
        let mut placed = Vec::new();
        for ino in 0..40u64 {
            a.server_fd_new(&h, 3, ino, n);
            let wide = ino % 2 == 0;
            let (addr, s) = a.server_assign(&h, 3, ino, wide, span(0x1_0000 * (ino + 1)));
            assert!(addr != 0);
            placed.push((ino, addr, s));
        }
        for &(ino, addr, s) in placed.iter().filter(|p| p.0 % 3 == 0) {
            a.server_fd_gone(&h, 3, ino, addr, s);
        }
        let want = (ranges(&a, false), ranges(&a, true));
        // a stale writer scribbles over the ranges; the rebuild gives back exactly the same lists
        a.rset(R32, 0, 0x1234, 0x10);
        a.a32(R64).store(0, Ordering::Relaxed);
        a.rebuild_ranges(&h, &init);
        assert_eq!((ranges(&a, false), ranges(&a, true)), want);
    }

    #[test]
    fn rebuilt_ranges_drop_files_outside_or_overlapping() {
        let (_v, a) = area();
        let h = a.lock(1, true).unwrap();
        let n = name_hash(b"o");
        let put = |ino: u64, addr: u64, size: u64| {
            let i = a.insert(&h, 8, ino, n).unwrap();
            a.set64(i, E_ADDR, addr);
            a.set64(i, E_ASIZE, size);
            a.set32(i, E_FDLIVE, 1);
            i
        };
        let good = put(1, 0x6000_0000, 0x2_0000);
        let overlap = put(2, 0x6001_0000, 0x2_0000);
        let outside = put(3, 0x9000_0000, 0x1_0000);
        a.rebuild_ranges(&h, &[(0x6000_0000, 0x10_0000)]);
        // of two overlapping files exactly one keeps its range; one outside the initial ranges none
        let kept = [good, overlap]
            .iter()
            .filter(|&&i| a.get64(i, E_ADDR) != 0)
            .count();
        assert_eq!(kept, 1, "one of the overlapping files");
        assert_eq!(a.get64(outside, E_ADDR), 0, "outside the initial ranges");
        let free: u64 = ranges(&a, false).iter().map(|r| r.1).sum();
        assert_eq!(
            free,
            0x10_0000 - 0x2_0000,
            "only the kept file's range is used"
        );
    }

    #[test]
    fn forged_ranges_neither_wrap_nor_panic() {
        let (_v, a) = area();
        let h = a.lock(1, true).unwrap();
        // a process wrote a range whose top overflows: allocation skips it, frees and carves
        // touching it do nothing (debug builds would panic on a wrapping add)
        a.a32(R64).store(1, Ordering::Relaxed);
        a.rset(R64, 0, u64::MAX - 0x1000, 0x10_0000);
        assert_eq!(a.alloc(&h, true, 0x1000), 0);
        a.free(&h, u64::MAX - 5, 100);
        a.free(&h, 0x7000_0000_0000, 0x1000);
        a.carve(&h, u64::MAX - 0x800, 0x1000);
        a.rebuild_ranges(&h, &[(u64::MAX - 10, 100), (0x6000_0000, 0x1000)]);
        assert_eq!(ranges(&a, false), std::vec![(0x6000_0000, 0x1000)]);
    }

    #[test]
    fn validation_makes_a_half_changed_copy_consistent() {
        let (_v, a) = area();
        let h = a.lock(1, true).unwrap();
        let n = name_hash(b"v");
        a.free(&h, 0x6000_0000, 0x1000_0000);
        let (i, _, _) = a
            .client_create(&h, 6, 1, n, Some((false, span(0x1000))), 900)
            .unwrap();
        // a writer died half way: an unknown state, a pending sum that disagrees, a count with no
        // pid, an address without a size
        a.set32(i, E_PENDING, 7);
        a.set32(i, E_CNT1, 3);
        let j = (i + 1) % FILES;
        a.set32(j, E_STATE, 99);
        let k = a.insert(&h, 6, 2, n).unwrap();
        a.set64(k, E_ADDR, 0x7000_0000);
        a.validate(&h);
        assert_eq!(a.get32(j, E_STATE), TOMB);
        assert_eq!(a.get32(i, E_PENDING), 1);
        assert_eq!(a.get32(i, E_CNT1), 0);
        assert_eq!((a.get64(k, E_ADDR), a.get64(k, E_ASIZE)), (0, 0));
        assert_eq!(a.find(&h, 6, 1), Some(i));
    }

    #[test]
    fn a_gone_process_leaves_no_pending_creation() {
        let (_v, a) = area();
        let h = a.lock(1, true).unwrap();
        a.free(&h, 0x6000_0000, 0x1000_0000);
        let n = name_hash(b"y");
        let (slot, _, _) = a
            .client_create(&h, 4, 9, n, Some((false, span(0x2000))), 700)
            .unwrap();
        a.client_create(&h, 4, 9, n, None, 700).unwrap();
        a.client_create(&h, 4, 9, n, None, 701).unwrap();
        assert!(
            a.client_create(&h, 4, 9, n, None, 702).is_none(),
            "two processes with pending creations already"
        );
        // 700 dies with two creations never queued: they go; 701's stays
        a.server_proc_gone(&h, 700);
        assert_eq!(a.find(&h, 4, 9), Some(slot));
        assert_eq!(a.get32(slot, E_PENDING), 1);
        a.server_pending_done(&h, slot, 4, 9, 701);
        assert_eq!(a.find(&h, 4, 9), None);
        assert_eq!(ranges(&a, false), std::vec![(0x6000_0000, 0x1000_0000)]);
    }

    #[test]
    fn a_descriptor_with_another_name_keeps_out_of_a_pending_entry() {
        let (_v, a) = area();
        let h = a.lock(1, true).unwrap();
        a.free(&h, 0x6000_0000, 0x1000_0000);
        let (n1, n2) = (name_hash(b"a"), name_hash(b"b"));
        let (slot, addr, _) = a
            .client_create(&h, 5, 5, n1, Some((false, span(0x1000))), 800)
            .unwrap();
        assert_eq!(a.server_fd_new(&h, 5, 5, n2), (0, NOT_SHARED));
        assert_eq!(a.get32(slot, E_FDLIVE), 0, "not counted");
        // with the same name it shares
        assert_eq!(a.server_fd_new(&h, 5, 5, n1).0, addr);
    }
}

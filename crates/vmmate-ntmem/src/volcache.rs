// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-ntmem/LICENSE)
//! Volume information answered from a short-lived per-process cache (patch 0033, hotspot
//! census, docs/perf/hotspots.md).
//!
//! Wine answers `FileFsVolumeInformation`, `FileFsAttributeInformation` and
//! `FileIdInformation` by asking mountmgr: a server round trip for the handle's unix name,
//! a walk of the drives, then open mountmgr's device, a synchronous ioctl that the driver
//! host process (vmmate-svchost or Wine's winedevice) serves, and a close; 0.4-0.7 ms per
//! call (CrossOver the same). Chromium/Electron asks for every file it opens (VSCodium:
//! ~12,000 calls during its start). The answer depends only on the drive (letter, or the
//! unix device when the file is outside every drive), so ntdll keeps the last answers here
//! for [`TTL_NS`] and asks mountmgr again after that: a label or drive change made by
//! another process is seen within that time.
//!
//! No allocation, no std: a fixed table guarded by a spin flag (entries are copied in and
//! out, never referenced from outside).

use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicBool, Ordering};

/// How long an answer is reused.
pub const TTL_NS: u64 = 2_000_000_000;
/// Largest answer kept (ntdll asks with a 512-byte buffer).
pub const MAX_DATA: usize = 512;
const SLOTS: usize = 8;

#[derive(Clone, Copy)]
struct Slot {
    used: bool,
    key: u64,
    at: u64,
    len: u32,
    data: [u8; MAX_DATA],
}

const EMPTY: Slot = Slot {
    used: false,
    key: 0,
    at: 0,
    len: 0,
    data: [0; MAX_DATA],
};

struct Cache {
    lock: AtomicBool,
    slots: UnsafeCell<[Slot; SLOTS]>,
}

// SAFETY: `slots` is only touched while `lock` is held.
unsafe impl Sync for Cache {}

static CACHE: Cache = Cache {
    lock: AtomicBool::new(false),
    slots: UnsafeCell::new([EMPTY; SLOTS]),
};

fn with<R>(f: impl FnOnce(&mut [Slot; SLOTS]) -> R) -> R {
    while CACHE
        .lock
        .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
        .is_err()
    {
        core::hint::spin_loop();
    }
    // SAFETY: the lock is held, so this is the only reference.
    let r = f(unsafe { &mut *CACHE.slots.get() });
    CACHE.lock.store(false, Ordering::Release);
    r
}

/// Copy a fresh answer for `key` into `out`; returns its length, or 0 on a miss.
pub fn get(key: u64, now: u64, out: &mut [u8]) -> usize {
    with(|slots| {
        for s in slots.iter() {
            if s.used && s.key == key && now >= s.at && now - s.at < TTL_NS {
                let n = (s.len as usize).min(out.len());
                out[..n].copy_from_slice(&s.data[..n]);
                return n;
            }
        }
        0
    })
}

/// Remember an answer (replaces the same key, else the oldest slot). Empty or oversized
/// answers are not kept.
pub fn put(key: u64, now: u64, data: &[u8]) {
    if data.is_empty() || data.len() > MAX_DATA {
        return;
    }
    with(|slots| {
        let i = slots
            .iter()
            .position(|s| s.used && s.key == key)
            .or_else(|| slots.iter().position(|s| !s.used))
            .unwrap_or_else(|| {
                let mut oldest = 0;
                for (j, s) in slots.iter().enumerate() {
                    if s.at < slots[oldest].at {
                        oldest = j;
                    }
                }
                oldest
            });
        let s = &mut slots[i];
        s.used = true;
        s.key = key;
        s.at = now;
        s.len = data.len() as u32;
        s.data[..data.len()].copy_from_slice(data);
    })
}

/// Forget every answer (ntdll calls it when this process changes a drive or a label).
pub fn clear() {
    with(|slots| {
        for s in slots.iter_mut() {
            s.used = false;
        }
    })
}

/// `vmm_volcache_get(key, now_ns, out, cap)`: length copied, 0 on a miss.
///
/// # Safety
/// `out` must be valid for `cap` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_volcache_get(key: u64, now_ns: u64, out: *mut u8, cap: u32) -> u32 {
    if out.is_null() || cap == 0 {
        return 0;
    }
    // SAFETY: the caller guarantees `out` is valid for `cap` bytes.
    let out = unsafe { core::slice::from_raw_parts_mut(out, cap as usize) };
    get(key, now_ns, out) as u32
}

/// `vmm_volcache_put(key, now_ns, data, len)`.
///
/// # Safety
/// `data` must be valid for `len` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_volcache_put(key: u64, now_ns: u64, data: *const u8, len: u32) {
    if data.is_null() {
        return;
    }
    // SAFETY: the caller guarantees `data` is valid for `len` bytes.
    put(key, now_ns, unsafe {
        core::slice::from_raw_parts(data, len as usize)
    });
}

/// `vmm_volcache_clear()`.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_volcache_clear() {
    clear();
}

#[cfg(test)]
mod tests {
    use super::*;

    // One test only: the cache is a process-wide static.
    #[test]
    fn hit_miss_ttl_replace_evict_clear() {
        clear();
        let mut out = [0u8; 64];
        assert_eq!(get(1, 10, &mut out), 0, "empty");
        put(1, 10, b"drive c");
        assert_eq!(get(1, 11, &mut out), 7);
        assert_eq!(&out[..7], b"drive c");
        // shorter buffer: truncated copy, as a short ioctl buffer would be
        let mut small = [0u8; 3];
        assert_eq!(get(1, 11, &mut small), 3);
        assert_eq!(&small, b"dri");
        // expired
        assert_eq!(get(1, 10 + TTL_NS, &mut out), 0);
        // clock going backwards is a miss, not a hit
        assert_eq!(get(1, 5, &mut out), 0);
        // replace same key
        put(1, 20, b"label 2");
        assert_eq!(get(1, 21, &mut out), 7);
        assert_eq!(&out[..7], b"label 2");
        // other keys, then eviction of the oldest
        for k in 2..=SLOTS as u64 {
            put(k, 100 + k, b"x");
        }
        put(99, 1000, b"new");
        assert_eq!(get(1, 1001, &mut out), 0, "oldest (key 1, at 20) evicted");
        assert_eq!(get(99, 1001, &mut out), 3);
        // oversized and empty answers are not kept
        put(7, 1002, &[0u8; MAX_DATA + 1]);
        put(50, 1002, b"");
        assert_eq!(get(50, 1003, &mut out), 0);
        assert_eq!(
            get(7, 1003, &mut out),
            1,
            "oversized put left the old answer"
        );
        clear();
        assert_eq!(get(99, 1001, &mut out), 0);
    }
}

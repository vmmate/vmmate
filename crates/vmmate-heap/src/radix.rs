// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-heap/LICENSE)
//! Address -> owner map at 64 KiB granularity: which segment or large block a pointer lies in.
//!
//! Two levels: the root (indexed by address bits 32..48 on 64-bit, a single entry on 32-bit) and
//! leaves of 65536 entries (bits 16..32), each allocated from the OS layer on first use and kept for
//! the process. Readers are lock-free (acquire loads); writers serialize on [`WRITE`].

use core::sync::atomic::{AtomicPtr, AtomicUsize, Ordering};

use crate::os;
use crate::sync::Lock;

pub const GRAN_SHIFT: u32 = 16;
pub const GRAN: usize = 1 << GRAN_SHIFT;
const LEAF_BITS: u32 = 16;
const ROOT_BITS: u32 = if usize::BITS == 64 { 16 } else { 0 };
const ROOT_LEN: usize = 1 << ROOT_BITS;
const LEAF_LEN: usize = 1 << LEAF_BITS;

type Leaf = [AtomicUsize; LEAF_LEN];

pub(crate) static ROOT: AtomicPtr<AtomicPtr<Leaf>> = AtomicPtr::new(core::ptr::null_mut());
static WRITE: Lock = Lock::new();

#[inline]
fn split(addr: usize) -> Option<(usize, usize)> {
    let g = addr >> GRAN_SHIFT;
    let r = g >> LEAF_BITS;
    (r < ROOT_LEN).then_some((r, g & (LEAF_LEN - 1)))
}

/// The owner recorded for `addr`'s granule, 0 when none.
#[inline]
pub fn lookup(addr: usize) -> usize {
    let Some((r, l)) = split(addr) else { return 0 };
    let root = ROOT.load(Ordering::Acquire);
    if root.is_null() {
        return 0;
    }
    // SAFETY: the root has ROOT_LEN entries and is never freed.
    let leaf = unsafe { (*root.add(r)).load(Ordering::Acquire) };
    if leaf.is_null() {
        return 0;
    }
    // SAFETY: leaves are LEAF_LEN entries and never freed.
    unsafe { (*leaf)[l].load(Ordering::Acquire) }
}

fn alloc_zeroed(bytes: usize) -> *mut u8 {
    let Some(os) = os::get() else {
        return core::ptr::null_mut();
    };
    // SAFETY: plain OS calls; the memory is ours on success.
    unsafe {
        let p = (os.reserve)(bytes, 0);
        if p.is_null() {
            return p;
        }
        if (os.commit)(p, bytes, 0) == 0 {
            (os.release)(p, bytes);
            return core::ptr::null_mut();
        }
        p
    }
}

/// Record `owner` (nonzero) for every granule of `[base, base + size)` (`base` granule-aligned),
/// or 0 to clear them. False when a leaf could not be allocated (nothing changed then).
pub fn set(base: usize, size: usize, owner: usize) -> bool {
    if size == 0 {
        return true;
    }
    let Some(end) = base.checked_add(size - 1) else {
        return false;
    };
    if split(end).is_none() {
        return false;
    }
    WRITE.lock();
    let ok = set_locked(base, end, owner);
    WRITE.unlock();
    ok
}

fn set_locked(base: usize, end: usize, owner: usize) -> bool {
    let mut root = ROOT.load(Ordering::Acquire);
    if root.is_null() {
        root = alloc_zeroed(ROOT_LEN * core::mem::size_of::<usize>()).cast();
        if root.is_null() {
            return false;
        }
        ROOT.store(root, Ordering::Release);
    }
    let (r0, _) = split(base).unwrap_or((0, 0));
    let (r1, _) = split(end).unwrap_or((0, 0));
    for r in r0..=r1 {
        // SAFETY: r < ROOT_LEN (split checked both ends).
        let slot = unsafe { &*root.add(r) };
        if slot.load(Ordering::Acquire).is_null() {
            if owner == 0 {
                continue;
            }
            let leaf: *mut Leaf = alloc_zeroed(core::mem::size_of::<Leaf>()).cast();
            if leaf.is_null() {
                return false;
            }
            slot.store(leaf, Ordering::Release);
        }
    }
    let mut g = base >> GRAN_SHIFT;
    while g <= end >> GRAN_SHIFT {
        let (r, l) = (g >> LEAF_BITS, g & (LEAF_LEN - 1));
        // SAFETY: r < ROOT_LEN; the leaf exists unless we are clearing an absent one.
        let leaf = unsafe { (*root.add(r)).load(Ordering::Acquire) };
        if !leaf.is_null() {
            // SAFETY: l < LEAF_LEN.
            unsafe { (*leaf)[l].store(owner, Ordering::Release) };
        }
        g += 1;
    }
    true
}

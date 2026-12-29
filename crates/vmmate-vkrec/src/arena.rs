// SPDX-License-Identifier: LGPL-2.1-or-later
//! Arena chunks and the process-wide pool they come from.
//!
//! A command buffer that is recording holds a list of chunks; records never move (rebased pointers are
//! absolute) and never span chunks. At End (or a discard) the list goes back to the pool, so memory
//! scales with the buffers recording at the moment, not with every buffer the app allocated
//! (outside-voice review, finding 1). The pool keeps up to [`POOL_MAX`] standard chunks; oversized
//! chunks (one record bigger than a chunk) are freed at once.

use core::cell::UnsafeCell;
use core::ffi::c_void;
use core::ptr;
use core::sync::atomic::{AtomicBool, Ordering};

/// A standard chunk, header included: four 16 KB pages.
pub const CHUNK: usize = 64 << 10;
/// The chunk header's size: records start this far into a chunk.
pub const HDR: usize = 16;
/// The payload of a standard chunk.
pub const PAYLOAD: usize = CHUNK - HDR;
/// Standard chunks the pool keeps (4 MiB).
pub const POOL_MAX: usize = 64;

/// A chunk's header; `cap` payload bytes follow it, `used` of them hold records.
#[repr(C)]
pub struct Chunk {
    pub next: *mut Chunk,
    pub used: u32,
    pub cap: u32,
}

const _: () = assert!(core::mem::size_of::<Chunk>() == HDR);

/// The glue's allocator (malloc and free of winevulkan's C runtime).
#[derive(Clone, Copy)]
pub struct Alloc {
    pub alloc: unsafe extern "C" fn(usize) -> *mut c_void,
    pub free: unsafe extern "C" fn(*mut c_void),
}

/// The free standard chunks, behind a spin lock taken twice per recorded command buffer (its first
/// chunk and its release), never per command.
pub struct Pool {
    lock: AtomicBool,
    inner: UnsafeCell<(*mut Chunk, usize)>,
}

// SAFETY: inner is only touched with the lock held.
unsafe impl Sync for Pool {}
// SAFETY: as above; the chunks belong to the pool, not to a thread.
unsafe impl Send for Pool {}

impl Default for Pool {
    fn default() -> Self {
        Self::new()
    }
}

impl Pool {
    pub const fn new() -> Self {
        Pool {
            lock: AtomicBool::new(false),
            inner: UnsafeCell::new((ptr::null_mut(), 0)),
        }
    }

    fn with<R>(&self, f: impl FnOnce(&mut (*mut Chunk, usize)) -> R) -> R {
        while self
            .lock
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            core::hint::spin_loop();
        }
        // SAFETY: the lock is held, so this is the only reference.
        let r = f(unsafe { &mut *self.inner.get() });
        self.lock.store(false, Ordering::Release);
        r
    }

    /// A chunk with at least `need` payload bytes, empty and unlinked; null when the allocator fails.
    pub fn get(&self, a: &Alloc, need: usize) -> *mut Chunk {
        let (c, cap) = if need <= PAYLOAD {
            let c = self.with(|(head, n)| {
                let c = *head;
                if !c.is_null() {
                    // SAFETY: pooled chunks are live and owned by the pool.
                    *head = unsafe { (*c).next };
                    *n -= 1;
                }
                c
            });
            if c.is_null() {
                // SAFETY: the glue's malloc.
                (unsafe { (a.alloc)(CHUNK) }.cast::<Chunk>(), PAYLOAD)
            } else {
                (c, PAYLOAD)
            }
        } else {
            let Some(size) = need.checked_add(HDR + 7).map(|s| s & !7) else {
                return ptr::null_mut();
            };
            if size > u32::MAX as usize {
                return ptr::null_mut();
            }
            // SAFETY: the glue's malloc.
            (unsafe { (a.alloc)(size) }.cast::<Chunk>(), size - HDR)
        };
        if c.is_null() {
            return c;
        }
        // SAFETY: c is a live allocation of at least HDR bytes, aligned for Chunk (malloc).
        unsafe {
            c.write(Chunk {
                next: ptr::null_mut(),
                used: 0,
                cap: cap as u32,
            })
        };
        c
    }

    /// Takes back a list of chunks (linked by `next`).
    ///
    /// # Safety
    /// `c` is null or a list of live chunks from [`Pool::get`] that the caller owns and no longer uses.
    pub unsafe fn put_list(&self, a: &Alloc, mut c: *mut Chunk) {
        while !c.is_null() {
            // SAFETY: every chunk of the list is live and owned by the caller until handed over here.
            let next = unsafe { (*c).next };
            // SAFETY: as above.
            let standard = unsafe { (*c).cap } as usize == PAYLOAD;
            let kept = standard
                && self.with(|(head, n)| {
                    if *n >= POOL_MAX {
                        return false;
                    }
                    // SAFETY: c is ours to link.
                    unsafe { (*c).next = *head };
                    *head = c;
                    *n += 1;
                    true
                });
            if !kept {
                // SAFETY: allocated by the glue's malloc and unlinked.
                unsafe { (a.free)(c.cast()) };
            }
            c = next;
        }
    }

    /// Standard chunks held now.
    pub fn len(&self) -> usize {
        self.with(|(_, n)| *n)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Frees every pooled chunk (tests, teardown).
    pub fn drain(&self, a: &Alloc) {
        let mut c = self.with(|(head, n)| {
            *n = 0;
            core::mem::replace(head, ptr::null_mut())
        });
        while !c.is_null() {
            // SAFETY: the list was the pool's and is now unreachable from it.
            let next = unsafe { (*c).next };
            // SAFETY: allocated by the glue's malloc.
            unsafe { (a.free)(c.cast()) };
            c = next;
        }
    }
}

/// The payload start of a chunk.
///
/// # Safety
/// `c` is a live chunk.
pub unsafe fn payload(c: *mut Chunk) -> *mut u8 {
    // SAFETY: the payload follows the header in the same allocation.
    unsafe { c.cast::<u8>().add(HDR) }
}

//! Render-target views that are no COM object are left unbound instead of faulting
//! (`VMMATE_D3D_VIEW_GUARD`, default on; `0` turns it off).
//!
//! Paint.NET 5 on Wine's d2d1 crashed about once in seven launches inside our
//! OMSetRenderTargets: d2d1's draw (`d2d_device_context_draw`) passed its target bitmap's
//! `rtv` field, and that field held 0x00800000, 0x01000000 or 0x02000000, a mapped page
//! whose first word is 0. The cast (a QueryInterface through the vtable) then read the null
//! vtable. Windows' runtime does
//! not fault there either: it rejects a view that is not one of its own.
//!
//! The check costs one load and two compares for a view of ours: the pointer's first word
//! (the vtable, the word the cast reads anyway) lies in this DLL's image. Only a view whose
//! vtable lies elsewhere, or a pointer on a 64 KiB boundary (no heap block ever starts
//! there, and all three faulting values do), takes the slow check: the pointer and its
//! vtable must be committed, readable memory and the vtable non-null. A pointer that fails
//! it is dropped from the call (the slot is unbound, the D3D11 meaning of a null view) and
//! logged, at most [`LINES`] times per process.
//!
//! Covered: the immediate context's OMSetRenderTargets (and ...AndUnorderedAccessViews, which
//! goes through it) and a deferred context's two (their RTVs and DSV, before the context takes
//! its counted copies). A foreign vtable that passed the slow check is remembered (four
//! entries), so a wrapping layer's views do not pay a VirtualQuery on every bind.
//!
//! The same invalid pointer values also reach other binds, d2d1's
//! DrawBitmap source view among them (0x00400000 and 0x00800000, null vtable, faulting in
//! the dynamic cast under `fastcast::of` and `refs::object_of`). So the guard also covers
//! the cast itself (`fastcast::any_slow` finds no object behind such a pointer, and
//! `fastcast::lookup` never matches a null vtable), every immediate-context bind (`bind`
//! holds it as an empty slot, never AddRef'd; one line per call) and a deferred context's
//! SetShaderResources (every stage).
//!
//! What it does not cover: a garbage pointer in unmapped memory that is not on a 64 KiB
//! boundary still faults on its first read, as before; the view guard only moves a fault
//! that would happen anyway, it never adds one.

use std::ops::Deref;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

use windows::Win32::System::Memory::{
    MEM_COMMIT, MEMORY_BASIC_INFORMATION, PAGE_GUARD, PAGE_NOACCESS, PAGE_PROTECTION_FLAGS,
    VirtualQuery,
};
use windows_core::Interface;

/// Lines logged per process.
const LINES: u32 = 16;
static DROPPED: AtomicU32 = AtomicU32::new(0);

/// The guard is on: `VMMATE_D3D_VIEW_GUARD` unset or anything but `0` (read once).
pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("VMMATE_D3D_VIEW_GUARD").map_or(true, |v| v != "0"))
}

/// Views dropped so far in this process.
#[cfg(test)]
pub(crate) fn dropped() -> u32 {
    DROPPED.load(Ordering::Relaxed)
}

/// Whether `[a, a + 8)` is committed, readable memory.
fn readable(a: usize) -> bool {
    let mut m = MEMORY_BASIC_INFORMATION::default();
    // SAFETY: a query of any address into an out structure of the size given.
    let n = unsafe { VirtualQuery(Some(a as *const _), &mut m, size_of_val(&m)) };
    let prot = m.Protect;
    n != 0
        && m.State == MEM_COMMIT
        && prot.0 != 0
        && prot & (PAGE_GUARD | PAGE_NOACCESS) == PAGE_PROTECTION_FLAGS(0)
        && a.checked_add(size_of::<usize>())
            .is_some_and(|e| e <= m.BaseAddress as usize + m.RegionSize)
}

/// Whether interface pointer `p` may be passed on: null, a view of ours, or a pointer to
/// readable memory whose first word is a non-null pointer to readable memory.
pub(crate) fn plausible(p: usize) -> bool {
    if p == 0 {
        return true;
    }
    if p < 0x1_0000 || !p.is_multiple_of(size_of::<usize>()) {
        return false;
    }
    if p.is_multiple_of(0x1_0000) && !readable(p) {
        return false;
    }
    // SAFETY: an aligned pointer the app passes as an interface pointer: the cast that
    // follows reads the same word (a 64 KiB-aligned one was checked readable above).
    let vt = unsafe { (p as *const usize).read() };
    if vt == 0 || !vt.is_multiple_of(size_of::<usize>()) {
        return false;
    }
    if super::fastcast::in_image(vt) || FOREIGN.iter().any(|f| f.load(Ordering::Relaxed) == vt) {
        return true;
    }
    let ok = readable(vt);
    if ok {
        let i = NEXT_FOREIGN.fetch_add(1, Ordering::Relaxed) as usize % FOREIGN.len();
        FOREIGN[i].store(vt, Ordering::Relaxed);
    }
    ok
}

/// Foreign vtables found readable lately (a wrapping layer's, an overlay's): the next view
/// with one of them skips the VirtualQuery. Replaced round-robin.
static FOREIGN: [AtomicUsize; 4] = [const { AtomicUsize::new(0) }; 4];
static NEXT_FOREIGN: AtomicU32 = AtomicU32::new(0);

#[cold]
pub(crate) fn report(what: &str, i: usize, p: usize) {
    let n = DROPPED.fetch_add(1, Ordering::Relaxed);
    if n < LINES {
        super::log_line(&format!(
            "view guard: {what} slot {i}: {p:#x} is no COM object; left unbound \
             (VMMATE_D3D_VIEW_GUARD=0 passes it on){}",
            if n + 1 == LINES {
                "; further ones not logged"
            } else {
                ""
            }
        ));
    }
}

/// The app's view slots with the dropped ones set to None: bitwise copies of the app's
/// pointers, never released (the references stay the app's); the vector itself is freed.
pub(crate) struct Screened<T>(Vec<Option<T>>);

impl<T> Deref for Screened<T> {
    type Target = [Option<T>];
    fn deref(&self) -> &[Option<T>] {
        &self.0
    }
}

impl<T> Drop for Screened<T> {
    fn drop(&mut self) {
        self.0.drain(..).for_each(std::mem::forget);
    }
}

/// `slots` with every pointer that is not [`plausible`] replaced by None, when there is
/// one (None: all of them pass, use `slots` as is).
pub(crate) fn screen<T: Interface>(what: &str, slots: &[Option<T>]) -> Option<Screened<T>> {
    let raw = |s: &Option<T>| s.as_ref().map_or(0, |v| v.as_raw() as usize);
    if slots.iter().all(|s| plausible(raw(s))) {
        return None;
    }
    Some(Screened(
        slots
            .iter()
            .enumerate()
            .map(|(i, s)| {
                let p = raw(s);
                if plausible(p) {
                    // SAFETY: a bitwise copy of an interface pointer, never released
                    // (Screened forgets it).
                    unsafe { std::mem::transmute_copy::<Option<T>, Option<T>>(s) }
                } else {
                    report(what, i, p);
                    None
                }
            })
            .collect(),
    ))
}

/// The app's `n` view slots at `p` as counted references, with the ones [`plausible`]
/// rejects as None when the guard is on (a deferred context records its own copies).
///
/// # Safety
/// `p` is null or points to `n` slots.
pub(crate) unsafe fn cloned<T: Interface>(
    what: &str,
    p: *const Option<T>,
    n: u32,
) -> Vec<Option<T>> {
    if p.is_null() || n == 0 {
        return Vec::new();
    }
    // SAFETY: per the contract.
    let s = unsafe { std::slice::from_raw_parts(p, n as usize) };
    match on().then(|| screen(what, s)).flatten() {
        Some(kept) => kept.to_vec(),
        None => s.to_vec(),
    }
}

/// A counted reference to the app's view `v`, None when the guard is on and rejects it.
pub(crate) fn cloned_one<T: Interface>(what: &str, v: Option<&T>) -> Option<T> {
    v.filter(|v| !on() || keep_one(what, v.as_raw() as usize))
        .cloned()
}

/// [`screen`] of one pointer: whether it may be passed on (else it was logged).
pub(crate) fn keep_one(what: &str, p: usize) -> bool {
    plausible(p) || {
        report(what, 0, p);
        false
    }
}

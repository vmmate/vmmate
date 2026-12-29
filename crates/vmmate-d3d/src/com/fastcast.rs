//! Cached dynamic casts of this DLL's own COM objects (`VMMATE_I686_GLUE=1`, default off).
//!
//! Every bind resolves the app's interface pointers to our objects: `cast_object_ref`
//! and `cast_to_any` are a QueryInterface through the vtable with windows-rs's
//! `DYNAMIC_CAST_IID`, which compares the IID with every interface of the object's chain
//! (128-bit compares, about 14 for a buffer) before it answers, then a virtual `type_id`.
//! Under the x86 emulator that was a fifth or more of the i686 face's samples in one game.
//! An interface pointer's first word is its vtable, and windows-rs's `#[implement]`
//! gives each (object type, interface) one vtable in this image, at a fixed offset in the
//! object (its vtable shims subtract the same offset): so the vtable alone names the type
//! and the object's address. The first cast of each vtable is the dynamic one, and it
//! records (vtable -> type, offset); later casts are one load and a probe of this table.
//!
//! Only vtables inside this DLL's image, of interface pointers that lie inside the object
//! they cast to, are recorded. An app (or an overlay) that gives an object a vtable of its
//! own (a copy in its memory, maybe freed and reused later), and windows-core's
//! weak-reference tear-off (a separate allocation that forwards the dynamic cast), are cast
//! dynamically every time, as before. Entries are never removed: vtables live as long as
//! the image. The casts read the vtable without calling it, so an app's hook of our
//! QueryInterface slot no longer sees these internal casts (Windows' runtime never calls
//! the app-visible QueryInterface for its own objects either).
//!
//! Off (`VMMATE_I686_GLUE` unset or not `1`): every cast is the dynamic one, as before.

use std::any::{Any, TypeId};
use std::cell::UnsafeCell;
use std::ffi::c_void;
use std::mem::MaybeUninit;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};

use windows_core::{ComObjectInner, IUnknown, IUnknownImpl, Interface};

/// 0: not read yet; 1: off; 2: on.
static MODE: AtomicU8 = AtomicU8::new(0);

/// The cached casts are on (`VMMATE_I686_GLUE=1`, read once).
#[inline]
pub(crate) fn on() -> bool {
    #[cfg(test)]
    if ANY_OVERRIDE.load(Ordering::Relaxed)
        && let Some(v) = OVERRIDE.with(|c| c.get())
    {
        return v;
    }
    match MODE.load(Ordering::Relaxed) {
        0 => init(),
        m => m == 2,
    }
}

#[cold]
fn init() -> bool {
    let v = from_env();
    MODE.store(if v { 2 } else { 1 }, Ordering::Relaxed);
    v
}

/// `VMMATE_I686_GLUE=1` in this process's environment.
pub(crate) fn from_env() -> bool {
    crate::allon::on("VMMATE_I686_GLUE")
}

#[cfg(test)]
thread_local! {
    /// This test thread's setting (None: the process's); other tests running in parallel
    /// keep theirs.
    static OVERRIDE: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

/// Tests compare both settings in one process (the casts answer the same either way): the
/// calling thread's setting only.
#[cfg(test)]
pub(crate) fn set_for_test(on: bool) {
    ANY_OVERRIDE.store(true, Ordering::Relaxed);
    OVERRIDE.with(|c| c.set(Some(on)));
}

/// Some test set a thread's override (until then `on` reads no thread-local: a cost run
/// measures the product's path).
#[cfg(test)]
static ANY_OVERRIDE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The process's setting, for a cost run of one setting (VMM_GLUE_MODE) alone in its process.
#[cfg(test)]
pub(crate) fn set_process_for_test(on: bool) {
    MODE.store(if on { 2 } else { 1 }, Ordering::Relaxed);
}

/// The calling test thread goes back to the process's setting.
#[cfg(test)]
pub(crate) fn clear_for_test() {
    OVERRIDE.with(|c| c.set(None));
}

/// What a vtable says about the object behind an interface pointer.
#[derive(Clone, Copy)]
pub(crate) struct Hit {
    /// The object's (`T::Outer`'s) address.
    pub(crate) outer: usize,
    tid: TypeId,
    /// `refs::kind_of` of the type: 1-based index among the bindable kinds, 0 for another.
    pub(crate) kind: u8,
}

#[derive(Clone, Copy)]
struct Data {
    tid: TypeId,
    /// Bytes from the object to the interface pointer.
    delta: usize,
    kind: u8,
}

struct Entry {
    /// 0: free; BUSY: being written; else the vtable address (published with Release
    /// after `data`).
    vt: AtomicUsize,
    data: UnsafeCell<MaybeUninit<Data>>,
}

// SAFETY: `data` is written once, by the thread that claimed the entry (0 -> BUSY), before
// `vt` publishes it (Release); readers read it only after an Acquire load of that `vt`.
unsafe impl Sync for Entry {}

const BUSY: usize = 1;
const SLOTS: usize = 256;
/// Probes per lookup or insert: a full neighbourhood means the dynamic cast (still correct).
const PROBES: usize = 16;

static TABLE: [Entry; SLOTS] = [const {
    Entry {
        vt: AtomicUsize::new(0),
        data: UnsafeCell::new(MaybeUninit::uninit()),
    }
}; SLOTS];

#[inline]
fn slot(vt: usize) -> usize {
    ((vt >> 3) as u32).wrapping_mul(0x9e37_79b9) as usize >> 24
}

/// The interface pointer's vtable.
///
/// # Safety
/// `p` is a live interface pointer (nonzero).
#[inline]
unsafe fn vtable(p: usize) -> usize {
    // SAFETY: per the contract, a COM interface pointer points at its vtable pointer.
    unsafe { *(p as *const usize) }
}

/// The recorded type of the object behind live interface pointer `p`, if its vtable was
/// recorded.
#[inline]
pub(crate) fn lookup(p: usize) -> Option<Hit> {
    if p == 0 {
        return None;
    }
    // SAFETY: the callers' interface pointers are live (they hold or borrow a reference).
    let vt = unsafe { vtable(p) };
    // a null vtable is no object, and it would match an empty entry (uninitialised data)
    if vt == 0 {
        return None;
    }
    let mut i = slot(vt);
    for _ in 0..PROBES {
        let e = &TABLE[i];
        let v = e.vt.load(Ordering::Acquire);
        if v == vt {
            // SAFETY: written before its publication (Acquire above), never again.
            let d = unsafe { (*e.data.get()).assume_init() };
            return Some(Hit {
                outer: p.wrapping_sub(d.delta),
                tid: d.tid,
                kind: d.kind,
            });
        }
        if v == 0 {
            return None;
        }
        i = (i + 1) % SLOTS;
    }
    None
}

static IMAGE: OnceLock<(usize, usize)> = OnceLock::new();

/// Reads this DLL's image range (`[base, end)`) for [`learn`] and [`in_image`] (the view
/// guard, `viewguard`). Called at device creation, never under one of our locks:
/// GetModuleHandleExW takes the loader lock, and casts run under the tally's lock
/// (`refs::object_of`). Until it ran, nothing is recorded (every cast is the dynamic one).
pub(crate) fn prepare() {
    IMAGE.get_or_init(|| {
        use windows::Win32::System::LibraryLoader::{
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
            GetModuleHandleExW,
        };
        let mut m = windows::Win32::Foundation::HMODULE::default();
        // SAFETY: an address inside this image; the handle is not counted (the image is
        // ours and outlives the call).
        let ok = unsafe {
            GetModuleHandleExW(
                GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS
                    | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
                windows_core::PCWSTR(&TABLE as *const _ as *const u16),
                &mut m,
            )
        };
        let base = m.0 as usize;
        if ok.is_err() || base == 0 {
            return (0, 0);
        }
        // SAFETY: a loaded image's headers: e_lfanew at 0x3c, SizeOfImage at the NT headers
        // + 0x50 (PE32 and PE32+ alike).
        let size = unsafe {
            let nt = base + *((base + 0x3c) as *const u32) as usize;
            *((nt + 0x50) as *const u32) as usize
        };
        (base, base + size)
    });
}

/// Whether `a` lies in this DLL's image (false until [`prepare`] ran).
#[inline]
pub(crate) fn in_image(a: usize) -> bool {
    IMAGE.get().is_some_and(|&(lo, hi)| a >= lo && a < hi)
}

/// Records what the dynamic cast found: `any` is the object behind `p`.
fn learn(p: usize, any: &dyn Any) {
    // SAFETY: `p` is live (the dynamic cast just answered through it).
    let vt = unsafe { vtable(p) };
    let Some(&(lo, hi)) = IMAGE.get() else {
        return;
    };
    if vt < lo || vt >= hi || vt <= BUSY {
        return;
    }
    let outer = any as *const dyn Any as *const c_void as usize;
    // only an interface field of the object itself: a pointer elsewhere that forwards the
    // dynamic cast (windows-core's weak-reference tear-off, a separate allocation with a
    // vtable in this image) has a different offset for every object
    if p < outer || p - outer >= std::mem::size_of_val(any) {
        return;
    }
    let tid = any.type_id();
    let d = Data {
        tid,
        delta: p.wrapping_sub(outer),
        kind: super::refs::kind_of(tid),
    };
    let mut i = slot(vt);
    for _ in 0..PROBES {
        let e = &TABLE[i];
        loop {
            match e.vt.load(Ordering::Acquire) {
                v if v == vt => return,
                0 => {
                    if e.vt
                        .compare_exchange(0, BUSY, Ordering::Acquire, Ordering::Acquire)
                        .is_ok()
                    {
                        // SAFETY: claimed (0 -> BUSY): no reader reads it before the Release.
                        unsafe { (*e.data.get()).write(d) };
                        e.vt.store(vt, Ordering::Release);
                        return;
                    }
                }
                // being written (maybe this vtable): probe on, a duplicate entry carries
                // the same data and the first one answers
                _ => break,
            }
        }
        i = (i + 1) % SLOTS;
    }
    // a full neighbourhood: this vtable is cast dynamically from now on (correct, slower);
    // said once, for an A/B that does not show the expected gain
    // (logged by `of`, outside the tally's lock this runs under)
    let _ = FULL.compare_exchange(0, vt, Ordering::Relaxed, Ordering::Relaxed);
}

/// The first vtable the table had no room for (0: none), logged once by [`of`].
static FULL: AtomicUsize = AtomicUsize::new(0);
static FULL_LOGGED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

#[cold]
fn log_full(vt: usize) {
    if !FULL_LOGGED.swap(true, Ordering::Relaxed) {
        super::log_line(&format!(
            "fastcast: table neighbourhood full ({SLOTS} slots, {PROBES} probes): vtable {vt:#x} and later ones stay uncached"
        ));
    }
}

/// The dynamic cast (`cast_to_any`) of live interface pointer `p`, recorded when on.
pub(crate) fn any_slow<'a>(p: usize) -> Option<&'a dyn Any> {
    // a pointer that is no COM object (a freed d2d1 bitmap's view field) is no object of ours
    if super::viewguard::on() && !super::viewguard::plausible(p) {
        return None;
    }
    let pp = p as *mut c_void;
    // SAFETY: a live interface pointer; the borrow ends with the caller's reference.
    let u = unsafe { IUnknown::from_raw_borrowed(&pp) }?;
    // any `#[implement]` type parameter: the object answers with its own `&dyn Any`
    let any = u.cast_to_any::<super::Buffer>().ok()?;
    if on() {
        learn(p, any);
    }
    // SAFETY: the object outlives the caller's use (it holds a reference).
    Some(unsafe { &*(any as *const dyn Any) })
}

/// The object of type `T` behind live interface pointer `p` (None for another type or a
/// foreign object): `cast_object_ref::<T>`, from the table when on.
#[inline]
pub(crate) fn object<'a, T>(p: usize) -> Option<&'a T::Outer>
where
    T: ComObjectInner,
    T::Outer: Any + 'static + IUnknownImpl<Impl = T>,
{
    if p == 0 {
        return None;
    }
    if on()
        && let Some(h) = lookup(p)
    {
        // SAFETY: the vtable is this type's (recorded from its dynamic cast): `outer` is
        // the live object.
        return (h.tid == TypeId::of::<T::Outer>())
            .then(|| unsafe { &*(h.outer as *const T::Outer) });
    }
    any_slow(p)?.downcast_ref::<T::Outer>()
}

/// [`object`] of an interface (`id_of!`, the hazard checks).
#[inline]
pub(crate) fn of<T, I: Interface>(i: &I) -> Option<&T::Outer>
where
    T: ComObjectInner,
    T::Outer: Any + 'static + IUnknownImpl<Impl = T>,
{
    let full = FULL.load(Ordering::Relaxed);
    if full != 0 {
        log_full(full);
    }
    object::<T>(i.as_raw() as usize)
}

/// The dynamic cast alone (tests compare it with [`object`]).
#[cfg(test)]
pub(crate) fn slow<'a, T>(p: usize) -> Option<&'a T::Outer>
where
    T: ComObjectInner,
    T::Outer: Any + 'static + IUnknownImpl<Impl = T>,
{
    let pp = p as *mut c_void;
    // SAFETY: a live interface pointer.
    let u = unsafe { IUnknown::from_raw_borrowed(&pp) }?;
    let o = u.cast_object_ref::<T>().ok()?;
    // SAFETY: as `any_slow`.
    Some(unsafe { &*(o as *const T::Outer) })
}

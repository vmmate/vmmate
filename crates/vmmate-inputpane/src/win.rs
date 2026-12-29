//! The Windows side: the class factory, the input pane object and the exports, and their tests
//! under Wine. The object is free-threaded (registered `ThreadingModel=Both`, as twinapi's): its
//! state is one mutex, and no app code (a handler's Release) runs while it is held.

use crate::{
    CLASS_E_CLASSNOTAVAILABLE, CLASS_E_NOAGGREGATION, CLSID_FRAMEWORK_INPUT_PANE, Cookies,
    E_INVALIDARG, E_NOINTERFACE, E_POINTER, Guid, Hresult, IID_ICLASS_FACTORY,
    IID_IFRAMEWORK_INPUT_PANE, IID_IUNKNOWN, Rect, S_FALSE, S_OK, location,
};
use std::ffi::c_void;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicU32, Ordering, fence};
use std::sync::{Mutex, MutexGuard};

type Qi = unsafe extern "system" fn(*mut c_void, *const Guid, *mut *mut c_void) -> Hresult;
type Count = unsafe extern "system" fn(*mut c_void) -> u32;

#[repr(C)]
struct UnkVtbl {
    qi: Qi,
    add_ref: Count,
    release: Count,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// One reference to an app's handler object: Release on drop.
struct Handler(*mut c_void);

// SAFETY: a handler is only AddRef'd (when stored) and Released (when dropped), from whichever
// thread unadvises or releases the pane, as Windows' free-threaded input pane does.
unsafe impl Send for Handler {}

impl Drop for Handler {
    fn drop(&mut self) {
        // SAFETY: self holds one reference to a live COM object (taken in advise).
        unsafe { ((**(self.0 as *mut *const UnkVtbl)).release)(self.0) };
    }
}

// ---------------------------------------------------------------------------------------
// The input pane

#[repr(C)]
struct PaneVtbl {
    unk: UnkVtbl,
    advise: unsafe extern "system" fn(*mut c_void, *mut c_void, *mut c_void, *mut u32) -> Hresult,
    advise_with_hwnd:
        unsafe extern "system" fn(*mut c_void, *mut c_void, *mut c_void, *mut u32) -> Hresult,
    unadvise: unsafe extern "system" fn(*mut c_void, u32) -> Hresult,
    location: unsafe extern "system" fn(*mut c_void, *mut Rect) -> Hresult,
}

#[repr(C)]
struct Pane {
    vt: *const PaneVtbl,
    refs: AtomicU32,
    handlers: Mutex<Cookies<Handler>>,
}

static PANE_VTBL: PaneVtbl = PaneVtbl {
    unk: UnkVtbl {
        qi: pane_qi,
        add_ref: pane_add_ref,
        release: pane_release,
    },
    advise: pane_advise,
    advise_with_hwnd: pane_advise,
    unadvise: pane_unadvise,
    location: pane_location,
};

/// # Safety
/// `this` is a live pane.
unsafe fn pane<'a>(this: *mut c_void) -> &'a Pane {
    // SAFETY: the caller's contract; the pointer is the Box's.
    unsafe { &*(this as *const Pane) }
}

unsafe extern "system" fn pane_qi(
    this: *mut c_void,
    iid: *const Guid,
    out: *mut *mut c_void,
) -> Hresult {
    if out.is_null() {
        return E_POINTER;
    }
    // SAFETY: checked non-null; the caller's out pointer.
    unsafe { *out = null_mut() };
    if iid.is_null() {
        return E_POINTER;
    }
    // SAFETY: checked non-null; a GUID by the interface's contract.
    let iid = unsafe { *iid };
    if iid != IID_IUNKNOWN && iid != IID_IFRAMEWORK_INPUT_PANE {
        return E_NOINTERFACE;
    }
    // SAFETY: this is a live pane (the caller holds a reference); out is writable.
    unsafe {
        pane_add_ref(this);
        *out = this;
    }
    S_OK
}

unsafe extern "system" fn pane_add_ref(this: *mut c_void) -> u32 {
    // SAFETY: the caller holds a reference.
    unsafe { pane(this) }.refs.fetch_add(1, Ordering::Relaxed) + 1
}

unsafe extern "system" fn pane_release(this: *mut c_void) -> u32 {
    // SAFETY: the caller holds a reference, given back here.
    let n = unsafe { pane(this) }.refs.fetch_sub(1, Ordering::Release) - 1;
    if n == 0 {
        fence(Ordering::Acquire);
        // SAFETY: the last reference: nothing else reaches the Box any more.
        let p = unsafe { Box::from_raw(this as *mut Pane) };
        let left = lock(&p.handlers).drain();
        drop(p);
        // the app's Release calls run with nothing of ours held
        drop(left);
    }
    n
}

/// Advise and AdviseWithHWND: the window (an IUnknown or an HWND) only names what the pane
/// would cover; the touch keyboard never shows, so it is not kept.
unsafe extern "system" fn pane_advise(
    this: *mut c_void,
    _window: *mut c_void,
    handler: *mut c_void,
    cookie: *mut u32,
) -> Hresult {
    if cookie.is_null() {
        return E_POINTER;
    }
    // SAFETY: checked non-null; the caller's out pointer.
    unsafe { *cookie = 0 };
    if handler.is_null() {
        return E_POINTER;
    }
    // SAFETY: handler is the app's live COM object (the interface's contract).
    unsafe { ((**(handler as *mut *const UnkVtbl)).add_ref)(handler) };
    let h = Handler(handler);
    // SAFETY: the caller holds a reference to the pane.
    let c = lock(&unsafe { pane(this) }.handlers).add(h);
    // SAFETY: checked non-null.
    unsafe { *cookie = c };
    S_OK
}

unsafe extern "system" fn pane_unadvise(this: *mut c_void, cookie: u32) -> Hresult {
    // SAFETY: the caller holds a reference to the pane.
    let h = lock(&unsafe { pane(this) }.handlers).remove(cookie);
    match h {
        // released here, after the lock
        Some(h) => {
            drop(h);
            S_OK
        }
        None => E_INVALIDARG,
    }
}

unsafe extern "system" fn pane_location(_this: *mut c_void, out: *mut Rect) -> Hresult {
    if out.is_null() {
        return E_POINTER;
    }
    // SAFETY: checked non-null; a RECT by the interface's contract.
    unsafe { out.write(location()) };
    S_OK
}

// ---------------------------------------------------------------------------------------
// The class factory (static: never freed, its counts are nominal)

#[repr(C)]
struct FactoryVtbl {
    unk: UnkVtbl,
    create_instance: unsafe extern "system" fn(
        *mut c_void,
        *mut c_void,
        *const Guid,
        *mut *mut c_void,
    ) -> Hresult,
    lock_server: unsafe extern "system" fn(*mut c_void, i32) -> Hresult,
}

#[repr(C)]
struct Factory {
    vt: &'static FactoryVtbl,
}

static FACTORY_VTBL: FactoryVtbl = FactoryVtbl {
    unk: UnkVtbl {
        qi: factory_qi,
        add_ref: factory_add_ref,
        release: factory_release,
    },
    create_instance: factory_create_instance,
    lock_server: factory_lock_server,
};

static FACTORY: Factory = Factory { vt: &FACTORY_VTBL };

fn factory_ptr() -> *mut c_void {
    &FACTORY as *const Factory as *mut c_void
}

unsafe extern "system" fn factory_qi(
    _this: *mut c_void,
    iid: *const Guid,
    out: *mut *mut c_void,
) -> Hresult {
    if out.is_null() {
        return E_POINTER;
    }
    // SAFETY: checked non-null.
    unsafe { *out = null_mut() };
    if iid.is_null() {
        return E_POINTER;
    }
    // SAFETY: checked non-null; a GUID by the interface's contract.
    let iid = unsafe { *iid };
    if iid != IID_IUNKNOWN && iid != IID_ICLASS_FACTORY {
        return E_NOINTERFACE;
    }
    // SAFETY: checked non-null.
    unsafe { *out = factory_ptr() };
    S_OK
}

unsafe extern "system" fn factory_add_ref(_this: *mut c_void) -> u32 {
    2
}

unsafe extern "system" fn factory_release(_this: *mut c_void) -> u32 {
    1
}

unsafe extern "system" fn factory_create_instance(
    _this: *mut c_void,
    outer: *mut c_void,
    iid: *const Guid,
    out: *mut *mut c_void,
) -> Hresult {
    if out.is_null() {
        return E_POINTER;
    }
    // SAFETY: checked non-null.
    unsafe { *out = null_mut() };
    if !outer.is_null() {
        return CLASS_E_NOAGGREGATION;
    }
    let p = Box::into_raw(Box::new(Pane {
        vt: &PANE_VTBL,
        refs: AtomicU32::new(1),
        handlers: Mutex::new(Cookies::new()),
    }))
    .cast::<c_void>();
    // SAFETY: p is a new pane holding one reference, given back after the QI.
    unsafe {
        let hr = pane_qi(p, iid, out);
        pane_release(p);
        hr
    }
}

unsafe extern "system" fn factory_lock_server(_this: *mut c_void, _lock: i32) -> Hresult {
    S_OK
}

// ---------------------------------------------------------------------------------------
// Exports

vmmate_modrt::exports! {
    module INPUTPANE = "vmmate_inputpane";
    fn DllGetClassObject(clsid: *const Guid, iid: *const Guid, out: *mut *mut c_void) -> Hresult
        => get_class_object;
    fn DllCanUnloadNow() -> Hresult => can_unload_now;
}

/// # Safety
/// The DllGetClassObject contract: `out` is null or writable, the GUIDs null or readable.
unsafe fn get_class_object(
    clsid: *const Guid,
    iid: *const Guid,
    out: *mut *mut c_void,
) -> Option<Hresult> {
    if out.is_null() {
        return Some(E_POINTER);
    }
    // SAFETY: checked non-null.
    unsafe { *out = null_mut() };
    if clsid.is_null() {
        return Some(E_POINTER);
    }
    // SAFETY: checked non-null.
    if unsafe { *clsid } != CLSID_FRAMEWORK_INPUT_PANE {
        return Some(CLASS_E_CLASSNOTAVAILABLE);
    }
    // SAFETY: the static factory; out checked non-null.
    Some(unsafe { factory_qi(factory_ptr(), iid, out) })
}

/// Never unloaded: the DLL is a few pages, and an app may keep the class factory (as twinapi
/// stays loaded on Windows).
fn can_unload_now() -> Option<Hresult> {
    Some(S_FALSE)
}

#[cfg(test)]
mod tests;

//! The COM objects and exports (Windows targets). Each object is an `Obj<T>`: up to [`SLOTS`]
//! interface pointers (vtables), a reference count, the class's data. Interface slot 0 also
//! answers IUnknown, IInspectable and IAgileObject (composition classes are
//! `marshaling_behavior(agile)`).
//!
//! Ownership follows the tree downwards only (target -> root -> children -> brush -> surface ->
//! swap chain, each a counted reference); a visual's parent is a weak pointer, cleared by the
//! parent when it lets the child go, so nothing cycles. Every object holds its compositor.
//! Locks: one mutex per object, at most one held at a time while walking; no app code and no
//! swap-chain call is made under any of them.

use crate::logic::{self, Insert, Placement, Shown, Stretch};
use crate::sys::*;
use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, Ordering, fence};
use std::sync::{Mutex, MutexGuard, OnceLock};

// ---------------------------------------------------------------------------------------
// Foreign COM pointers

#[repr(C)]
struct UnkVtbl {
    qi: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
}

/// An owned reference to a COM object: Release on drop.
pub(crate) struct Ref(*mut c_void);

// SAFETY: every object held through a Ref is agile: this DLL's own objects (atomic counts,
// state behind mutexes), the app's event delegates (WinRT delegates are agile) and Wine's dxgi
// swap chains (thread-safe COM objects).
unsafe impl Send for Ref {}
// SAFETY: as Send: a Ref only calls AddRef/Release and the interface's own methods.
unsafe impl Sync for Ref {}

impl Ref {
    /// A new reference to `p`.
    ///
    /// # Safety
    /// `p` is a live COM interface pointer.
    unsafe fn borrowed(p: *mut c_void) -> Ref {
        // SAFETY: p is a live COM pointer (the caller's contract): its first word is the vtable.
        unsafe { ((**(p as *mut *const UnkVtbl)).add_ref)(p) };
        Ref(p)
    }

    fn into_raw(self) -> *mut c_void {
        let p = self.0;
        std::mem::forget(self);
        p
    }

    /// QueryInterface for `iid`.
    fn query(&self, iid: &GUID) -> Option<Ref> {
        let mut out = null_mut();
        // SAFETY: self holds a live COM pointer; out is writable.
        let hr = unsafe { ((**(self.0 as *mut *const UnkVtbl)).qi)(self.0, iid, &mut out) };
        (hr >= 0 && !out.is_null()).then_some(Ref(out))
    }

    pub(crate) fn addr(&self) -> usize {
        self.0 as usize
    }
}

impl Clone for Ref {
    fn clone(&self) -> Self {
        // SAFETY: self holds a reference, so the object is live.
        unsafe { Ref::borrowed(self.0) }
    }
}

impl Drop for Ref {
    fn drop(&mut self) {
        // SAFETY: self holds one reference, given back here.
        unsafe { ((**(self.0 as *mut *const UnkVtbl)).release)(self.0) };
    }
}

pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// An HSTRING copy of `s` into `*out` (empty: the null HSTRING).
///
/// # Safety
/// `out` is null or writable.
unsafe fn hstring(s: &str, out: *mut *mut c_void) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }
    if s.is_empty() {
        // SAFETY: checked non-null.
        unsafe { *out = null_mut() };
        return S_OK;
    }
    let Some(c) = combase() else {
        return E_FAIL;
    };
    let w: Vec<u16> = s.encode_utf16().collect();
    // SAFETY: w is valid for its length; out is writable (checked non-null, caller's contract).
    unsafe { (c.create_string)(w.as_ptr(), w.len() as u32, out) }
}

// ---------------------------------------------------------------------------------------
// This DLL's objects

pub(crate) const SLOTS: usize = 5;

#[repr(C)]
pub(crate) struct Obj<T> {
    vt: [*const c_void; SLOTS],
    refs: AtomicU32,
    pub(crate) d: T,
}

pub(crate) trait Class: Sized + 'static {
    /// The vtables of the interface slots (null: unused).
    fn vt(&self) -> [*const c_void; SLOTS];
    /// The slot answering `iid` (for WinRT objects, IUnknown, IInspectable and IAgileObject:
    /// slot 0; for plain COM objects, only IUnknown: slot 0).
    fn slot(&self, iid: &GUID) -> Option<usize>;
    fn name(&self) -> &'static str;
}

/// A new object (one reference: its slot 0 interface).
pub(crate) fn new<T: Class>(d: T) -> Ref {
    let b = Box::new(Obj {
        vt: d.vt(),
        refs: AtomicU32::new(1),
        d,
    });
    Ref(Box::into_raw(b).cast())
}

/// The object behind interface slot `I`'s pointer.
///
/// # Safety
/// `this` is slot `I` of a live `Obj<T>`.
pub(crate) unsafe fn obj<'a, T, const I: usize>(this: *mut c_void) -> &'a Obj<T> {
    // SAFETY: slot I is the I-th pointer of the object (the caller's contract).
    unsafe { &*((this as *mut *const c_void).sub(I) as *const Obj<T>) }
}

/// The object a Ref made by `new::<T>` (or a clone of one) holds by its slot 0.
///
/// # Safety
/// `r` holds slot 0 of an `Obj<T>`.
pub(crate) unsafe fn of<T>(r: &Ref) -> &Obj<T> {
    // SAFETY: the caller's contract; the reference keeps the object alive while r lives.
    unsafe { obj::<T, 0>(r.0) }
}

/// A new reference to the object (slot 0), unless its count already reached zero (it is being
/// destroyed): a weak pointer's upgrade. The caller holds the lock that the object's Drop takes
/// to clear the weak pointer, so the memory is still there.
///
/// # Safety
/// `o` points to an `Obj<T>` whose memory is live for the call.
unsafe fn upgrade<T>(o: *const Obj<T>) -> Option<Ref> {
    // SAFETY: the caller's contract.
    let refs = unsafe { &(*o).refs };
    let mut n = refs.load(Ordering::Relaxed);
    while n > 0 {
        match refs.compare_exchange_weak(n, n + 1, Ordering::Acquire, Ordering::Relaxed) {
            Ok(_) => return Some(Ref(o as *mut c_void)),
            Err(now) => n = now,
        }
    }
    None
}

/// Interface slot `slot` of the object `r` holds by slot 0, as a new reference.
///
/// # Safety
/// `r` holds slot 0 of an `Obj<T>` and `slot` is one of its non-null slots.
unsafe fn iface(r: &Ref, slot: usize) -> Ref {
    let o = r.clone();
    // SAFETY: the caller's contract; the clone's reference moves to the slot pointer.
    Ref(unsafe { (o.into_raw() as *mut *const c_void).add(slot) } as *mut c_void)
}

/// The object behind an app-supplied interface pointer when it is one of ours of class `T`
/// (its vtable pointer is one of `vts`): its slot 0 as a new reference.
///
/// # Safety
/// `p` is null or a live COM interface pointer.
pub(crate) unsafe fn ours(p: *mut c_void, vts: &[[*const c_void; SLOTS]]) -> Option<Ref> {
    if p.is_null() {
        return None;
    }
    // SAFETY: p is a live COM pointer (the caller's contract): its first word is the vtable.
    let vt = unsafe { *(p as *const *const c_void) };
    for set in vts {
        for (i, v) in set.iter().enumerate() {
            if !v.is_null() && *v == vt {
                // SAFETY: the vtable says p is slot i of an Obj<T>; the borrow adds a reference.
                return Some(unsafe {
                    Ref::borrowed((p as *mut *const c_void).sub(i) as *mut c_void)
                });
            }
        }
    }
    None
}

type QiFn = unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT;
type RefFn = unsafe extern "system" fn(*mut c_void) -> u32;
type IidsFn = unsafe extern "system" fn(*mut c_void, *mut u32, *mut *mut GUID) -> HRESULT;
type NameFn = unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> HRESULT;
type TrustFn = unsafe extern "system" fn(*mut c_void, *mut i32) -> HRESULT;
pub(crate) type OutFn = unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> HRESULT;
pub(crate) type InFn = unsafe extern "system" fn(*mut c_void, *mut c_void) -> HRESULT;
pub(crate) type VoidFn = unsafe extern "system" fn(*mut c_void) -> HRESULT;

#[repr(C)]
pub(crate) struct Unk {
    qi: QiFn,
    add_ref: RefFn,
    release: RefFn,
}

#[repr(C)]
struct Insp {
    unk: Unk,
    get_iids: IidsFn,
    get_name: NameFn,
    get_trust: TrustFn,
}

unsafe extern "system" fn qi_inner<T: Class, const I: usize, const WINRT: bool>(
    this: *mut c_void,
    iid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    if out.is_null() || iid.is_null() {
        return E_POINTER;
    }
    // SAFETY: this is slot I of an Obj<T> (the vtable's own type); iid and out are the
    // caller's, checked non-null.
    unsafe {
        let base = (this as *mut *const c_void).sub(I);
        let o = &*(base as *const Obj<T>);
        let iid = &*iid;
        let slot = if *iid == IID_IUNKNOWN
            || (WINRT && (*iid == IID_IINSPECTABLE || *iid == IID_IAGILEOBJECT))
        {
            Some(0)
        } else {
            o.d.slot(iid)
        };
        match slot.filter(|&s| s < SLOTS && !o.vt[s].is_null()) {
            Some(s) => {
                o.refs.fetch_add(1, Ordering::Relaxed);
                *out = base.add(s) as *mut c_void;
                S_OK
            }
            None => {
                *out = null_mut();
                E_NOINTERFACE
            }
        }
    }
}

unsafe extern "system" fn add_ref<T, const I: usize>(this: *mut c_void) -> u32 {
    // SAFETY: this is slot I of a live Obj<T>.
    unsafe { obj::<T, I>(this) }
        .refs
        .fetch_add(1, Ordering::Relaxed)
        + 1
}

unsafe extern "system" fn release<T, const I: usize>(this: *mut c_void) -> u32 {
    // SAFETY: this is slot I of a live Obj<T> made by `new` (a Box); the last reference frees it.
    unsafe {
        let o = (this as *mut *const c_void).sub(I) as *mut Obj<T>;
        let n = (*o).refs.fetch_sub(1, Ordering::Release) - 1;
        if n == 0 {
            fence(Ordering::Acquire);
            drop(Box::from_raw(o));
        }
        n
    }
}

unsafe extern "system" fn get_iids(_: *mut c_void, n: *mut u32, iids: *mut *mut GUID) -> HRESULT {
    if n.is_null() || iids.is_null() {
        return E_POINTER;
    }
    // SAFETY: both out pointers checked non-null (the caller's).
    unsafe {
        *n = 0;
        *iids = null_mut();
    }
    S_OK
}

unsafe extern "system" fn get_name<T: Class, const I: usize>(
    this: *mut c_void,
    out: *mut *mut c_void,
) -> HRESULT {
    // SAFETY: this is slot I of a live Obj<T>; out is the caller's (null checked in hstring).
    unsafe { hstring(obj::<T, I>(this).d.name(), out) }
}

unsafe extern "system" fn get_trust(_: *mut c_void, out: *mut i32) -> HRESULT {
    // SAFETY: out is the caller's (null checked in put). BaseTrust.
    unsafe { put(out, 0) }
}

const fn unk<T: Class, const I: usize>() -> Unk {
    Unk {
        qi: qi_inner::<T, I, true>,
        add_ref: add_ref::<T, I>,
        release: release::<T, I>,
    }
}

/// Plain IUnknown vtable header (does not answer IInspectable or IAgileObject).
pub(crate) const fn unk_plain<T: Class, const I: usize>() -> Unk {
    Unk {
        qi: qi_inner::<T, I, false>,
        add_ref: add_ref::<T, I>,
        release: release::<T, I>,
    }
}

const fn insp<T: Class, const I: usize>() -> Insp {
    Insp {
        unk: unk::<T, I>(),
        get_iids,
        get_name: get_name::<T, I>,
        get_trust,
    }
}

pub(crate) fn vt_ptr<V>(v: &'static V) -> *const c_void {
    (v as *const V).cast()
}

pub(crate) const NO: *const c_void = std::ptr::null();

/// Writes `r` (given away) to `*out`.
///
/// # Safety
/// `out` is null or writable.
pub(crate) unsafe fn give(out: *mut *mut c_void, r: Option<Ref>) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }
    // SAFETY: checked non-null; writable (caller's contract).
    unsafe { *out = r.map_or(null_mut(), Ref::into_raw) };
    S_OK
}

/// Writes `v` to `*out`.
///
/// # Safety
/// `out` is null or writable.
pub(crate) unsafe fn put<T>(out: *mut T, v: T) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }
    // SAFETY: checked non-null; writable (caller's contract).
    unsafe { *out = v };
    S_OK
}

/// Clears an out pointer and answers E_NOTIMPL (the members phase 1 does not serve).
///
/// # Safety
/// `out` is null or writable.
pub(crate) unsafe fn notimpl(out: *mut *mut c_void) -> HRESULT {
    if !out.is_null() {
        // SAFETY: checked non-null.
        unsafe { *out = null_mut() };
    }
    E_NOTIMPL
}

// ---------------------------------------------------------------------------------------
// Compositor

const WM_NOTIFY: u32 = WM_APP + 0x0dc0;
const WM_GONE: u32 = WM_APP + 0x0dc1;

pub(crate) struct Compositor {
    st: Mutex<CompState>,
    /// Its thread's message-only window (CommitNeeded / implicit commits), 0 if none.
    hwnd: AtomicIsize,
    dirty: AtomicBool,
    /// Explicit-commit compositor (DirectComposition v1): no notification window and
    /// `changed()` returns at once so nothing shows before `IDCompositionDevice::Commit`.
    explicit: bool,
    /// Held across a whole commit (diff and apply), so commits apply in order. Only ever
    /// taken with `try_lock` (see [`commit`]).
    commit_lock: Mutex<()>,
    /// A commit was asked for while another thread held `commit_lock`: the holder runs it.
    commit_req: AtomicBool,
}

#[derive(Default)]
struct CompState {
    /// The targets (weak: a target unregisters itself in its Drop).
    targets: Vec<usize>,
    /// Swap chains shown now (key: their IVmmCompositionSwapChain pointer) and the references
    /// that keep them alive until they are detached.
    shown: HashMap<usize, Shown>,
    chains: HashMap<usize, Ref>,
    /// The CompositorController that owns this compositor (weak), with its CommitNeeded handlers.
    controller: usize,
    handlers: Vec<(i64, Ref)>,
    next_token: i64,
}

/// The live compositors by their window (the window procedure finds them here). An entry goes
/// when its window is destroyed (WM_NCDESTROY: its thread exited or the compositor let it go)
/// or with its compositor, and only by its own owner: a window handle value is reused after
/// the window is gone, and a new compositor's window may get it ([`logic::Owners`]).
static LIVE: Mutex<Option<logic::Owners>> = Mutex::new(None);

/// HWNDs that have a DesktopWindowTarget.
static COMPOSED: Mutex<Option<HashSet<isize>>> = Mutex::new(None);

impl Class for Compositor {
    fn vt(&self) -> [*const c_void; SLOTS] {
        [
            vt_ptr(&COMPOSITOR_VT),
            vt_ptr(&INTEROP_VT),
            vt_ptr(&DESKTOP_INTEROP_VT),
            vt_ptr(&COMPOSITOR_CLOSE_VT),
            NO,
        ]
    }
    fn slot(&self, iid: &GUID) -> Option<usize> {
        [
            IID_ICOMPOSITOR,
            IID_ICOMPOSITORINTEROP,
            IID_ICOMPOSITORDESKTOPINTEROP,
            IID_ICLOSABLE,
        ]
        .iter()
        .position(|i| i == iid)
    }
    fn name(&self) -> &'static str {
        "Windows.UI.Composition.Compositor"
    }
}

impl Drop for Compositor {
    fn drop(&mut self) {
        // the registered address is the Obj's: d sits after the vtables and the count
        let me = self as *const Compositor as usize - std::mem::offset_of!(Obj<Compositor>, d);
        let h = self.hwnd.load(Ordering::Acquire);
        // Only a window still ours is asked to go (one destroyed with its thread cleared its
        // entry, and its handle value may now be another compositor's window).
        if h != 0 && lock(&LIVE).as_mut().is_some_and(|m| m.remove_if(h, me)) {
            // the window belongs to its thread: ask it to go
            // SAFETY: posting to a window handle has no memory preconditions.
            unsafe { PostMessageW(h as HWND, WM_GONE, me, 0) };
        }
        let st = std::mem::take(&mut *lock(&self.st));
        for (_, c) in st.chains {
            set_target(&c, None);
        }
    }
}

fn class_name() -> &'static [u16] {
    static N: OnceLock<Vec<u16>> = OnceLock::new();
    N.get_or_init(|| wide("VmmDcompCompositor"))
}

unsafe extern "system" fn notify_proc(h: HWND, m: u32, w: usize, l: isize) -> isize {
    match m {
        WM_NOTIFY => {
            let c = {
                let live = lock(&LIVE);
                live.as_ref()
                    .and_then(|m| m.get(h as isize))
                    // SAFETY: an entry is removed (under LIVE) by the compositor's Drop before
                    // its memory goes, so the object is there while LIVE is held.
                    .and_then(|o| unsafe { upgrade(o as *const Obj<Compositor>) })
            };
            if let Some(c) = c {
                // SAFETY: LIVE holds Obj<Compositor> slot 0 pointers.
                commit_needed(unsafe { of::<Compositor>(&c) }, &c);
            }
            0
        }
        WM_GONE => {
            // its compositor gave it up (and removed its entry); never a window a newer
            // compositor owns
            if lock(&LIVE)
                .as_ref()
                .and_then(|m| m.get(h as isize))
                .is_none()
            {
                // SAFETY: the window is this thread's own.
                unsafe { DestroyWindow(h) };
            }
            0
        }
        WM_NCDESTROY => {
            // destroyed (its thread exited, or WM_GONE): a compositor still holding it stops
            // posting to the handle, which another window may get next
            let mut live = lock(&LIVE);
            if let Some(own) = live.as_mut()
                && let Some(o) = own.get(h as isize)
            {
                // SAFETY: o is an Obj<Compositor> whose Drop removes this entry under LIVE
                // (held) before its memory goes.
                let c = unsafe { &*(o as *const Obj<Compositor>) };
                let _ =
                    c.d.hwnd
                        .compare_exchange(h as isize, 0, Ordering::AcqRel, Ordering::Acquire);
                own.remove_if(h as isize, o);
            }
            drop(live);
            // SAFETY: the default procedure.
            unsafe { DefWindowProcW(h, m, w, l) }
        }
        // SAFETY: the default procedure for everything else.
        _ => unsafe { DefWindowProcW(h, m, w, l) },
    }
}

/// The calling thread's notification window for a new compositor (0 if it cannot be made).
fn notify_window() -> isize {
    static CLASS: OnceLock<bool> = OnceLock::new();
    let mut module = null_mut();
    // SAFETY: the address of a function of this module; out is writable.
    unsafe {
        GetModuleHandleExW(
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
            notify_proc as *const () as *const u16,
            &mut module,
        )
    };
    let ok = *CLASS.get_or_init(|| {
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: 0,
            lpfnWndProc: Some(notify_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: module,
            hIcon: null_mut(),
            hCursor: null_mut(),
            hbrBackground: null_mut(),
            lpszMenuName: std::ptr::null(),
            lpszClassName: class_name().as_ptr(),
            hIconSm: null_mut(),
        };
        // SAFETY: wc is a valid class description.
        unsafe { RegisterClassExW(&wc) != 0 }
    });
    if !ok {
        return 0;
    }
    // SAFETY: a message-only window of the registered class.
    unsafe {
        CreateWindowExW(
            0,
            class_name().as_ptr(),
            std::ptr::null(),
            0,
            0,
            0,
            0,
            0,
            HWND_MESSAGE,
            null_mut(),
            module,
            null_mut(),
        ) as isize
    }
}

fn new_compositor() -> Ref {
    let c = new(Compositor {
        st: Mutex::new(CompState::default()),
        hwnd: AtomicIsize::new(0),
        dirty: AtomicBool::new(false),
        explicit: false,
        commit_lock: Mutex::new(()),
        commit_req: AtomicBool::new(false),
    });
    let h = notify_window();
    if h != 0 {
        // SAFETY: c holds slot 0 of an Obj<Compositor>.
        unsafe { of::<Compositor>(&c) }
            .d
            .hwnd
            .store(h, Ordering::Release);
        lock(&LIVE)
            .get_or_insert_with(logic::Owners::default)
            .insert(h, c.addr());
    }
    trace!("compositor {:#x} (window {h:#x})", c.addr());
    c
}

/// A compositor without a notification window that commits only on explicit `Commit()`
/// calls (DirectComposition v1).
pub(crate) fn new_explicit_compositor() -> Ref {
    let c = new(Compositor {
        st: Mutex::new(CompState::default()),
        hwnd: AtomicIsize::new(0),
        dirty: AtomicBool::new(false),
        explicit: true,
        commit_lock: Mutex::new(()),
        commit_req: AtomicBool::new(false),
    });
    trace!("explicit compositor {:#x}", c.addr());
    c
}

/// Something changed: once per batch, tell the compositor's thread (CommitNeeded with a
/// controller, an implicit commit without one). Posted to the creating thread's message queue,
/// as Windows raises it through that thread's DispatcherQueue: a thread that never pumps
/// messages gets no CommitNeeded (on Windows neither; such a thread can still Commit itself).
/// The window is gone with its thread (WM_NCDESTROY cleared `hwnd`): nothing is posted then.
/// Explicit compositors (DirectComposition v1) return at once.
fn changed(c: &Ref) {
    // SAFETY: every object's `comp` is slot 0 of an Obj<Compositor>.
    let o = unsafe { of::<Compositor>(c) };
    if o.d.explicit {
        return;
    }
    if !o.d.dirty.swap(true, Ordering::AcqRel) {
        let h = o.d.hwnd.load(Ordering::Acquire);
        if h != 0 {
            // SAFETY: no memory preconditions.
            unsafe { PostMessageW(h as HWND, WM_NOTIFY, 0, 0) };
        }
    }
}

#[repr(C)]
struct TypedHandlerVtbl {
    unk: UnkVtbl,
    invoke: unsafe extern "system" fn(*mut c_void, *mut c_void, *mut c_void) -> HRESULT,
}

fn commit_needed(o: &Obj<Compositor>, c: &Ref) {
    o.d.dirty.store(false, Ordering::Release);
    let (controller, handlers) = {
        let st = lock(&o.d.st);
        let ctl = (st.controller != 0)
            // SAFETY: the controller clears this pointer (under st) in its Drop.
            .then(|| unsafe { upgrade(st.controller as *const Obj<Controller>) })
            .flatten();
        (
            ctl,
            st.handlers
                .iter()
                .map(|(_, h)| h.clone())
                .collect::<Vec<_>>(),
        )
    };
    match controller {
        Some(ctl) => {
            for h in &handlers {
                // SAFETY: h is a TypedEventHandler<CompositorController, Object> (add_CommitNeeded's
                // argument type); the sender lives for the call (ctl holds it).
                let hr = unsafe {
                    ((**(h.0 as *mut *const TypedHandlerVtbl)).invoke)(h.0, ctl.0, null_mut())
                };
                if hr < 0 {
                    trace!("CommitNeeded handler failed: {:#x}", hr as u32);
                }
            }
        }
        None => commit(o, c),
    }
}

/// IDXGISwapChain1::GetDesc1's description (the size is all a commit needs).
#[repr(C)]
#[derive(Default)]
struct SwapChainDesc1 {
    width: u32,
    height: u32,
    rest: [u32; 10],
}

#[repr(C)]
struct SwapChain1Vtbl {
    unk: UnkVtbl,
    others: [*const c_void; 15],
    get_desc1: unsafe extern "system" fn(*mut c_void, *mut SwapChainDesc1) -> HRESULT,
}

#[repr(C)]
struct VmmChainVtbl {
    unk: UnkVtbl,
    set_target: unsafe extern "system" fn(
        *mut c_void,
        HWND,
        *const logic::Rect,
        *const logic::Rect,
    ) -> HRESULT,
}

/// IVmmCompositionSwapChain::SetCompositionTarget.
fn set_target(chain: &Ref, at: Option<Shown>) {
    // SAFETY: chain is an IVmmCompositionSwapChain (queried for that IID); the rects live for
    // the call.
    let hr = unsafe {
        let vt = &**(chain.0 as *mut *const VmmChainVtbl);
        match at {
            Some(s) => (vt.set_target)(chain.0, s.hwnd as HWND, &s.at.src, &s.at.dst),
            None => (vt.set_target)(chain.0, null_mut(), std::ptr::null(), std::ptr::null()),
        }
    };
    trace!(
        "swap chain {:#x} -> {:?}: {:#x}",
        chain.addr(),
        at.map(|s| (s.hwnd, s.at)),
        hr as u32
    );
}

/// One visible swap chain found by a commit's walk.
struct Draw {
    chain: Ref,
    shown: Shown,
}

/// Commit: where every visible swap chain of every target shows now, applied as the
/// difference to the last commit.
pub(crate) fn commit(o: &Obj<Compositor>, _c: &Ref) {
    // Commits never block on each other. set_target takes the device's multithread lock
    // (in dxgi), and an app may call Commit while it holds that lock (ID3D10Multithread::
    // Enter): blocking on commit_lock there would deadlock against a commit that holds
    // commit_lock and waits for the multithread lock. Instead the holder runs a commit
    // asked for meanwhile again after its own (Commit is asynchronous: its effect shows
    // when the compositor gets to it); the re-run walks the tree as it is then, so applies
    // stay in order. SeqCst on commit_req: a request stored before the holder's final
    // load is seen by it, one stored after it sees the lock free (try_lock again).
    o.d.commit_req.store(true, Ordering::SeqCst);
    loop {
        let guard = match o.d.commit_lock.try_lock() {
            Ok(g) => g,
            Err(std::sync::TryLockError::Poisoned(p)) => p.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => return,
        };
        while o.d.commit_req.swap(false, Ordering::SeqCst) {
            commit_once(o);
        }
        drop(guard);
        if !o.d.commit_req.load(Ordering::SeqCst) {
            return;
        }
    }
}

/// One commit (under `commit_lock`).
fn commit_once(o: &Obj<Compositor>) {
    let targets: Vec<Ref> = {
        let st = lock(&o.d.st);
        st.targets
            .iter()
            // SAFETY: a target removes itself (under st) in its Drop.
            .filter_map(|&t| unsafe { upgrade(t as *const Obj<Target>) })
            .collect()
    };
    let mut draws = Vec::new();
    for t in &targets {
        // SAFETY: targets holds Obj<Target> slot 0 pointers.
        let t = unsafe { of::<Target>(t) };
        let root = lock(&t.d.st).root.clone();
        // SAFETY: IsWindow has no memory preconditions.
        if t.d.closed.load(Ordering::Acquire) || unsafe { IsWindow(t.d.hwnd as HWND) } == 0 {
            continue;
        }
        if let Some(root) = root {
            walk(&root, (0.0, 0.0), 0, t.d.hwnd, &mut draws);
        }
    }
    let now: Vec<(usize, Shown)> = draws.iter().map(|d| (d.chain.addr(), d.shown)).collect();
    let (set, detach) = {
        let mut st = lock(&o.d.st);
        let (next, set, detach) = logic::diff(&st.shown, &now);
        st.shown = next;
        for d in &draws {
            st.chains
                .entry(d.chain.addr())
                .or_insert_with(|| d.chain.clone());
        }
        let set: Vec<(Ref, Shown)> = set
            .into_iter()
            .filter_map(|(k, s)| st.chains.get(&k).map(|c| (c.clone(), s)))
            .collect();
        let detach: Vec<Ref> = detach
            .into_iter()
            .filter_map(|k| st.chains.remove(&k))
            .collect();
        (set, detach)
    };
    trace!(
        "commit: {} shown, {} set, {} detached",
        now.len(),
        set.len(),
        detach.len()
    );
    for c in &detach {
        set_target(c, None);
    }
    for (c, s) in &set {
        set_target(c, Some(*s));
    }
}

/// The visible swap chains of `v`'s subtree (tree order), `origin` its parent's position.
fn walk(v: &Ref, origin: (f32, f32), depth: usize, hwnd: isize, out: &mut Vec<Draw>) {
    if depth > logic::MAX_DEPTH {
        return;
    }
    // SAFETY: tree links hold Obj<Visual> slot 0 pointers.
    let o = unsafe { of::<Visual>(v) };
    let (pos, size, brush, content, children) = {
        let s = lock(&o.d.st);
        if !s.visible || s.opacity <= 0.0 || s.closed {
            return;
        }
        let pos = (
            logic::sane(origin.0 + s.offset[0] + s.tx[0]),
            logic::sane(origin.1 + s.offset[1] + s.tx[1]),
        );
        (
            pos,
            s.size,
            s.brush.clone(),
            s.content.clone(),
            s.children.clone(),
        )
    };
    if let Some(b) = brush.as_ref() {
        // SAFETY: a sprite's brush is an Obj<Brush> slot 0 pointer.
        let b = unsafe { of::<Brush>(b) };
        let (surface, stretch, h, vr) = {
            let s = lock(&b.d.st);
            (s.surface.clone(), s.stretch, s.h, s.v)
        };
        // only a surface of ours (any ICompositionSurface may be set) is shown
        if let Some(sur) = surface
            .as_ref()
            // SAFETY: s holds a live COM pointer; `ours` only reads its vtable pointer.
            .and_then(|s| unsafe { ours(s.0, &[SURFACE_VTS]) })
        {
            // SAFETY: just checked to be an Obj<Surface>.
            let sur = unsafe { of::<Surface>(&sur) };
            let mut desc = SwapChainDesc1::default();
            // SAFETY: dxgi is an IDXGISwapChain1 (queried for it); desc is writable.
            let hr = unsafe {
                ((**(sur.d.dxgi.0 as *mut *const SwapChain1Vtbl)).get_desc1)(
                    sur.d.dxgi.0,
                    &mut desc,
                )
            };
            if hr >= 0
                && let Some(at) = logic::place(
                    pos,
                    (size[0], size[1]),
                    (desc.width, desc.height),
                    stretch,
                    h,
                    vr,
                )
            {
                out.push(Draw {
                    chain: sur.d.chain.clone(),
                    shown: Shown { hwnd, at },
                });
            }
        }
    }
    if let Some(sur) = content.as_ref() {
        // SAFETY: VisState.content is always an Obj<Surface> slot 0 pointer.
        let sur = unsafe { of::<Surface>(sur) };
        out.push(Draw {
            chain: sur.d.chain.clone(),
            shown: Shown {
                hwnd,
                at: logic::place_natural(pos),
            },
        });
    }
    for c in &children {
        walk(c, pos, depth + 1, hwnd, out);
    }
}

// --- ICompositor

#[repr(C)]
struct CompositorVtbl {
    b: Insp,
    color_kf: OutFn,
    color_brush: OutFn,
    color_brush_with: unsafe extern "system" fn(*mut c_void, Color, *mut *mut c_void) -> HRESULT,
    container: OutFn,
    cubic: unsafe extern "system" fn(*mut c_void, V2, V2, *mut *mut c_void) -> HRESULT,
    effect_factory:
        unsafe extern "system" fn(*mut c_void, *mut c_void, *mut *mut c_void) -> HRESULT,
    effect_factory_props: unsafe extern "system" fn(
        *mut c_void,
        *mut c_void,
        *mut c_void,
        *mut *mut c_void,
    ) -> HRESULT,
    expression: OutFn,
    expression_with:
        unsafe extern "system" fn(*mut c_void, *mut c_void, *mut *mut c_void) -> HRESULT,
    inset_clip: OutFn,
    inset_clip_with:
        unsafe extern "system" fn(*mut c_void, f32, f32, f32, f32, *mut *mut c_void) -> HRESULT,
    linear: OutFn,
    property_set: OutFn,
    quaternion_kf: OutFn,
    scalar_kf: OutFn,
    scoped_batch: unsafe extern "system" fn(*mut c_void, i32, *mut *mut c_void) -> HRESULT,
    sprite: OutFn,
    surface_brush: OutFn,
    surface_brush_with:
        unsafe extern "system" fn(*mut c_void, *mut c_void, *mut *mut c_void) -> HRESULT,
    target_for_view: OutFn,
    v2_kf: OutFn,
    v3_kf: OutFn,
    v4_kf: OutFn,
    commit_batch: unsafe extern "system" fn(*mut c_void, i32, *mut *mut c_void) -> HRESULT,
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq)]
struct V2 {
    x: f32,
    y: f32,
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq)]
struct V3 {
    x: f32,
    y: f32,
    z: f32,
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq)]
struct V4 {
    x: f32,
    y: f32,
    z: f32,
    w: f32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq)]
struct M4 {
    m: [f32; 16],
}

/// Windows.UI.Color (A, R, G, B bytes).
#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq)]
struct Color {
    a: u8,
    r: u8,
    g: u8,
    b: u8,
}

/// The compositor whose ICompositor (slot 0) `this` is, as a new reference.
///
/// # Safety
/// `this` is slot `I` of a live Obj<Compositor>.
unsafe fn comp_ref<const I: usize>(this: *mut c_void) -> Ref {
    // SAFETY: the caller's contract: slot 0 is I pointers before.
    unsafe { Ref::borrowed((this as *mut *const c_void).sub(I) as *mut c_void) }
}

unsafe extern "system" fn c_out_notimpl(_: *mut c_void, out: *mut *mut c_void) -> HRESULT {
    // SAFETY: out is the caller's.
    unsafe { notimpl(out) }
}
unsafe extern "system" fn c_int_out_notimpl(
    _: *mut c_void,
    _: i32,
    out: *mut *mut c_void,
) -> HRESULT {
    // SAFETY: out is the caller's.
    unsafe { notimpl(out) }
}
unsafe extern "system" fn c_ptr_out_notimpl(
    _: *mut c_void,
    _: *mut c_void,
    out: *mut *mut c_void,
) -> HRESULT {
    // SAFETY: out is the caller's.
    unsafe { notimpl(out) }
}
unsafe extern "system" fn c_ptr2_out_notimpl(
    _: *mut c_void,
    _: *mut c_void,
    _: *mut c_void,
    out: *mut *mut c_void,
) -> HRESULT {
    // SAFETY: out is the caller's.
    unsafe { notimpl(out) }
}
unsafe extern "system" fn c_cubic(_: *mut c_void, _: V2, _: V2, out: *mut *mut c_void) -> HRESULT {
    // SAFETY: out is the caller's.
    unsafe { notimpl(out) }
}
unsafe extern "system" fn c_inset(
    _: *mut c_void,
    _: f32,
    _: f32,
    _: f32,
    _: f32,
    out: *mut *mut c_void,
) -> HRESULT {
    // SAFETY: out is the caller's.
    unsafe { notimpl(out) }
}

fn new_brush(comp: Ref, kind: BrushKind) -> Ref {
    new(Brush {
        comp,
        kind,
        st: Mutex::new(BrushState::default()),
    })
}

unsafe extern "system" fn c_color_brush(this: *mut c_void, out: *mut *mut c_void) -> HRESULT {
    // SAFETY: this is slot 0 of an Obj<Compositor>; out is the caller's.
    unsafe {
        let b = new_brush(comp_ref::<0>(this), BrushKind::Color);
        give(out, Some(b))
    }
}

unsafe extern "system" fn c_color_brush_with(
    this: *mut c_void,
    c: Color,
    out: *mut *mut c_void,
) -> HRESULT {
    // SAFETY: as c_color_brush.
    unsafe {
        let b = new_brush(comp_ref::<0>(this), BrushKind::Color);
        lock(&of::<Brush>(&b).d.st).color = c;
        give(out, Some(b))
    }
}

pub(crate) fn new_visual(comp: Ref, sprite: bool) -> Ref {
    new(Visual {
        comp,
        sprite,
        st: Mutex::new(VisState::default()),
    })
}

unsafe extern "system" fn c_container(this: *mut c_void, out: *mut *mut c_void) -> HRESULT {
    // SAFETY: this is slot 0 of an Obj<Compositor>; out is the caller's. The default
    // interface of ContainerVisual is IContainerVisual (slot 1).
    unsafe {
        let v = new_visual(comp_ref::<0>(this), false);
        give(out, Some(iface(&v, 1)))
    }
}

unsafe extern "system" fn c_sprite(this: *mut c_void, out: *mut *mut c_void) -> HRESULT {
    // SAFETY: as c_container; SpriteVisual's default interface ISpriteVisual is slot 2.
    unsafe {
        let v = new_visual(comp_ref::<0>(this), true);
        trace!("CreateSpriteVisual {:#x}", v.addr());
        give(out, Some(iface(&v, 2)))
    }
}

unsafe extern "system" fn c_surface_brush(this: *mut c_void, out: *mut *mut c_void) -> HRESULT {
    // SAFETY: this is slot 0 of an Obj<Compositor>; out is the caller's.
    unsafe {
        give(
            out,
            Some(new_brush(comp_ref::<0>(this), BrushKind::Surface)),
        )
    }
}

unsafe extern "system" fn c_surface_brush_with(
    this: *mut c_void,
    surface: *mut c_void,
    out: *mut *mut c_void,
) -> HRESULT {
    // SAFETY: this is slot 0 of an Obj<Compositor>; surface is the caller's interface pointer
    // (or null); out is the caller's.
    unsafe {
        let b = new_brush(comp_ref::<0>(this), BrushKind::Surface);
        lock(&of::<Brush>(&b).d.st).surface = (!surface.is_null()).then(|| Ref::borrowed(surface));
        give(out, Some(b))
    }
}

static COMPOSITOR_VT: CompositorVtbl = CompositorVtbl {
    b: insp::<Compositor, 0>(),
    color_kf: c_out_notimpl,
    color_brush: c_color_brush,
    color_brush_with: c_color_brush_with,
    container: c_container,
    cubic: c_cubic,
    effect_factory: c_ptr_out_notimpl,
    effect_factory_props: c_ptr2_out_notimpl,
    expression: c_out_notimpl,
    expression_with: c_ptr_out_notimpl,
    inset_clip: c_out_notimpl,
    inset_clip_with: c_inset,
    linear: c_out_notimpl,
    property_set: c_out_notimpl,
    quaternion_kf: c_out_notimpl,
    scalar_kf: c_out_notimpl,
    scoped_batch: c_int_out_notimpl,
    sprite: c_sprite,
    surface_brush: c_surface_brush,
    surface_brush_with: c_surface_brush_with,
    target_for_view: c_out_notimpl,
    v2_kf: c_out_notimpl,
    v3_kf: c_out_notimpl,
    v4_kf: c_out_notimpl,
    commit_batch: c_int_out_notimpl,
};

// --- ICompositorInterop

#[repr(C)]
struct InteropVtbl {
    unk: Unk,
    for_handle: unsafe extern "system" fn(*mut c_void, *mut c_void, *mut *mut c_void) -> HRESULT,
    for_swap_chain:
        unsafe extern "system" fn(*mut c_void, *mut c_void, *mut *mut c_void) -> HRESULT,
    graphics_device:
        unsafe extern "system" fn(*mut c_void, *mut c_void, *mut *mut c_void) -> HRESULT,
}

/// Wraps a composition swap chain in an `Obj<Surface>`, or None if `chain` is not one of our
/// composition swap chains (`IVmmCompositionSwapChain` + `IDXGISwapChain1`).
///
/// # Safety
/// `chain` is null or a live COM interface pointer.
pub(crate) unsafe fn make_swap_chain_surface(comp: Ref, chain: *mut c_void) -> Option<Ref> {
    if chain.is_null() {
        return None;
    }
    // SAFETY: chain is the caller's live COM pointer.
    let chain = unsafe { Ref::borrowed(chain) };
    let (Some(vmm), Some(dxgi)) = (
        chain.query(&IID_IVMMCOMPOSITIONSWAPCHAIN),
        chain.query(&IID_IDXGISWAPCHAIN1),
    ) else {
        trace!(
            "swap chain surface ({:#x}): not a composition swap chain",
            chain.addr()
        );
        return None;
    };
    trace!("swap chain surface ({:#x})", vmm.addr());
    Some(new(Surface {
        _comp: comp,
        chain: vmm,
        dxgi,
    }))
}

unsafe extern "system" fn i_for_swap_chain(
    this: *mut c_void,
    chain: *mut c_void,
    out: *mut *mut c_void,
) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }
    // SAFETY: out checked non-null.
    unsafe { *out = null_mut() };
    // SAFETY: this is slot 1 of an Obj<Compositor>.
    let comp = unsafe { comp_ref::<1>(this) };
    // SAFETY: chain is the caller's live COM pointer (or null).
    let Some(sur) = (unsafe { make_swap_chain_surface(comp, chain) }) else {
        return E_INVALIDARG;
    };
    // SAFETY: out checked non-null.
    unsafe { give(out, Some(sur)) }
}

static INTEROP_VT: InteropVtbl = InteropVtbl {
    unk: unk::<Compositor, 1>(),
    for_handle: c_ptr_out_notimpl,
    for_swap_chain: i_for_swap_chain,
    graphics_device: c_ptr_out_notimpl,
};

// --- ICompositorDesktopInterop

#[repr(C)]
struct DesktopInteropVtbl {
    unk: Unk,
    create_target: unsafe extern "system" fn(*mut c_void, HWND, i32, *mut *mut c_void) -> HRESULT,
    ensure_on_thread: unsafe extern "system" fn(*mut c_void, u32) -> HRESULT,
}

/// Validates `hwnd` (live window of this process, not already composed) and registers a new
/// `Obj<Target>` on `comp`. Shared by `ICompositorDesktopInterop::CreateDesktopWindowTarget`
/// and `IDCompositionDevice::CreateTargetForHwnd`.
pub(crate) fn create_target_obj(comp: &Ref, hwnd: HWND, topmost: bool) -> Result<Ref, HRESULT> {
    let mut pid = 0u32;
    // SAFETY: plain window queries; pid is writable.
    let owned = unsafe { IsWindow(hwnd) != 0 && GetWindowThreadProcessId(hwnd, &mut pid) != 0 }
        // SAFETY: no preconditions.
        && pid == unsafe { GetCurrentProcessId() };
    if !owned {
        trace!(
            "CreateTargetForHwnd({:#x}): not a window of this process",
            hwnd as usize
        );
        return Err(E_INVALIDARG);
    }
    if !lock(&COMPOSED)
        .get_or_insert_with(HashSet::new)
        .insert(hwnd as isize)
    {
        return Err(E_WINDOW_ALREADY_COMPOSED);
    }
    let t = new(Target {
        comp: comp.clone(),
        hwnd: hwnd as isize,
        topmost,
        closed: AtomicBool::new(false),
        st: Mutex::new(TargetState::default()),
    });
    // SAFETY: comp is slot 0 of an Obj<Compositor>.
    lock(&unsafe { of::<Compositor>(comp) }.d.st)
        .targets
        .push(t.addr());
    trace!(
        "CreateTargetForHwnd({:#x}, topmost {topmost}) = {:#x}",
        hwnd as usize,
        t.addr()
    );
    Ok(t)
}

unsafe extern "system" fn d_create_target(
    this: *mut c_void,
    hwnd: HWND,
    topmost: i32,
    out: *mut *mut c_void,
) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }
    // SAFETY: out checked non-null.
    unsafe { *out = null_mut() };
    // SAFETY: this is slot 2 of an Obj<Compositor>.
    let comp = unsafe { comp_ref::<2>(this) };
    let t = match create_target_obj(&comp, hwnd, topmost != 0) {
        Ok(t) => t,
        Err(hr) => return hr,
    };
    // SAFETY: out checked non-null.
    unsafe { give(out, Some(t)) }
}

unsafe extern "system" fn d_ensure_on_thread(_: *mut c_void, _: u32) -> HRESULT {
    S_OK
}

static DESKTOP_INTEROP_VT: DesktopInteropVtbl = DesktopInteropVtbl {
    unk: unk::<Compositor, 2>(),
    create_target: d_create_target,
    ensure_on_thread: d_ensure_on_thread,
};

// --- IClosable (shared layout)

#[repr(C)]
struct ClosableVtbl {
    b: Insp,
    close: VoidFn,
}

unsafe extern "system" fn compositor_close(_: *mut c_void) -> HRESULT {
    // Closing a compositor: its objects stay usable until released (nothing to free early).
    S_OK
}

static COMPOSITOR_CLOSE_VT: ClosableVtbl = ClosableVtbl {
    b: insp::<Compositor, 3>(),
    close: compositor_close,
};

// ---------------------------------------------------------------------------------------
// CompositorController

struct Controller {
    comp: Ref,
}

impl Class for Controller {
    fn vt(&self) -> [*const c_void; SLOTS] {
        [
            vt_ptr(&CONTROLLER_VT),
            vt_ptr(&CONTROLLER_CLOSE_VT),
            NO,
            NO,
            NO,
        ]
    }
    fn slot(&self, iid: &GUID) -> Option<usize> {
        [IID_ICOMPOSITORCONTROLLER, IID_ICLOSABLE]
            .iter()
            .position(|i| i == iid)
    }
    fn name(&self) -> &'static str {
        "Windows.UI.Composition.Core.CompositorController"
    }
}

impl Drop for Controller {
    fn drop(&mut self) {
        let handlers = {
            // SAFETY: comp is slot 0 of an Obj<Compositor>.
            let mut st = lock(&unsafe { of::<Compositor>(&self.comp) }.d.st);
            st.controller = 0;
            std::mem::take(&mut st.handlers)
        };
        // the app's delegates are released outside the lock (their Release may run app code)
        drop(handlers);
    }
}

#[repr(C)]
struct ControllerVtbl {
    b: Insp,
    compositor: OutFn,
    commit: VoidFn,
    ensure_previous: OutFn,
    add_commit_needed: unsafe extern "system" fn(*mut c_void, *mut c_void, *mut i64) -> HRESULT,
    remove_commit_needed: unsafe extern "system" fn(*mut c_void, i64) -> HRESULT,
}

unsafe extern "system" fn ctl_compositor(this: *mut c_void, out: *mut *mut c_void) -> HRESULT {
    // SAFETY: this is slot 0 of an Obj<Controller>; out is the caller's.
    unsafe { give(out, Some(obj::<Controller, 0>(this).d.comp.clone())) }
}

unsafe extern "system" fn ctl_commit(this: *mut c_void) -> HRESULT {
    // SAFETY: this is slot 0 of an Obj<Controller>; comp is slot 0 of an Obj<Compositor>.
    unsafe {
        let c = &obj::<Controller, 0>(this).d.comp;
        let o = of::<Compositor>(c);
        o.d.dirty.store(false, Ordering::Release);
        commit(o, c);
    }
    S_OK
}

unsafe extern "system" fn ctl_add(
    this: *mut c_void,
    handler: *mut c_void,
    token: *mut i64,
) -> HRESULT {
    if handler.is_null() || token.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: this is slot 0 of an Obj<Controller>; handler is the caller's live delegate;
    // token checked non-null.
    unsafe {
        let o = obj::<Controller, 0>(this);
        let mut st = lock(&of::<Compositor>(&o.d.comp).d.st);
        st.next_token += 1;
        let t = st.next_token;
        st.handlers.push((t, Ref::borrowed(handler)));
        *token = t;
    }
    S_OK
}

unsafe extern "system" fn ctl_remove(this: *mut c_void, token: i64) -> HRESULT {
    let gone = {
        // SAFETY: this is slot 0 of an Obj<Controller>.
        let o = unsafe { obj::<Controller, 0>(this) };
        // SAFETY: comp is slot 0 of an Obj<Compositor>.
        let mut st = lock(&unsafe { of::<Compositor>(&o.d.comp) }.d.st);
        let i = st.handlers.iter().position(|(t, _)| *t == token);
        i.map(|i| st.handlers.remove(i))
    };
    // the handler is released here, outside the lock (its Release may run app code)
    drop(gone);
    S_OK
}

static CONTROLLER_VT: ControllerVtbl = ControllerVtbl {
    b: insp::<Controller, 0>(),
    compositor: ctl_compositor,
    commit: ctl_commit,
    ensure_previous: c_out_notimpl,
    add_commit_needed: ctl_add,
    remove_commit_needed: ctl_remove,
};

unsafe extern "system" fn controller_close(this: *mut c_void) -> HRESULT {
    // Close: the CommitNeeded delegates go (outside the lock: their Release may run app code)
    let handlers = {
        // SAFETY: this is slot 1 of a live Obj<Controller>; comp is slot 0 of an Obj<Compositor>.
        let o = unsafe { obj::<Controller, 1>(this) };
        // SAFETY: as above.
        let mut st = lock(&unsafe { of::<Compositor>(&o.d.comp) }.d.st);
        std::mem::take(&mut st.handlers)
    };
    drop(handlers);
    S_OK
}

static CONTROLLER_CLOSE_VT: ClosableVtbl = ClosableVtbl {
    b: insp::<Controller, 1>(),
    close: controller_close,
};

fn new_controller() -> Ref {
    let comp = new_compositor();
    let ctl = new(Controller { comp: comp.clone() });
    // SAFETY: comp is slot 0 of an Obj<Compositor>.
    lock(&unsafe { of::<Compositor>(&comp) }.d.st).controller = ctl.addr();
    trace!("CompositorController {:#x}", ctl.addr());
    ctl
}

// ---------------------------------------------------------------------------------------
// ICompositionObject (shared by visuals, brushes and targets: each has a `comp`)

trait HasComp {
    fn comp(&self) -> &Ref;
    /// IClosable::Close: let the outgoing references go.
    fn close(&self);
}

#[repr(C)]
struct CompObjVtbl {
    b: Insp,
    compositor: OutFn,
    dispatcher: OutFn,
    properties: OutFn,
    start_animation: unsafe extern "system" fn(*mut c_void, *mut c_void, *mut c_void) -> HRESULT,
    stop_animation: InFn,
}

unsafe extern "system" fn co_compositor<T: HasComp, const I: usize>(
    this: *mut c_void,
    out: *mut *mut c_void,
) -> HRESULT {
    // SAFETY: this is slot I of a live Obj<T>; out is the caller's.
    unsafe { give(out, Some(obj::<T, I>(this).d.comp().clone())) }
}

unsafe extern "system" fn co_dispatcher(_: *mut c_void, out: *mut *mut c_void) -> HRESULT {
    // no CoreDispatcher on the desktop: null, as for desktop compositors
    // SAFETY: out is the caller's.
    unsafe { give(out, None) }
}

unsafe extern "system" fn co_animation(_: *mut c_void, _: *mut c_void, _: *mut c_void) -> HRESULT {
    E_NOTIMPL
}

unsafe extern "system" fn co_stop(_: *mut c_void, _: *mut c_void) -> HRESULT {
    E_NOTIMPL
}

const fn comp_obj<T: Class + HasComp, const I: usize>() -> CompObjVtbl {
    CompObjVtbl {
        b: insp::<T, I>(),
        compositor: co_compositor::<T, I>,
        dispatcher: co_dispatcher,
        properties: c_out_notimpl,
        start_animation: co_animation,
        stop_animation: co_stop,
    }
}

unsafe extern "system" fn closable_close<T: HasComp, const I: usize>(this: *mut c_void) -> HRESULT {
    // SAFETY: this is slot I of a live Obj<T>.
    let o = unsafe { obj::<T, I>(this) };
    o.d.close();
    changed(o.d.comp());
    S_OK
}

const fn closable<T: Class + HasComp, const I: usize>() -> ClosableVtbl {
    ClosableVtbl {
        b: insp::<T, I>(),
        close: closable_close::<T, I>,
    }
}

// ---------------------------------------------------------------------------------------
// Visual, ContainerVisual, SpriteVisual

pub(crate) struct Visual {
    pub(crate) comp: Ref,
    sprite: bool,
    pub(crate) st: Mutex<VisState>,
}

pub(crate) struct VisState {
    anchor: V2,
    backface: i32,
    pub(crate) border: i32,
    center: V3,
    pub(crate) composite: i32,
    pub(crate) interpolation: i32,
    visible: bool,
    pub(crate) offset: [f32; 3],
    pub(crate) tx: [f32; 2],
    opacity: f32,
    orientation: V4,
    angle: f32,
    axis: V3,
    scale: V3,
    size: [f32; 2],
    transform: M4,
    /// Weak: the parent (an Obj<Visual>) clears it when it lets this visual go.
    parent: usize,
    /// The root of a target (a root cannot be a child).
    root_of: u32,
    children: Vec<Ref>,
    brush: Option<Ref>,
    /// DirectComposition v1 visual content (Obj<Surface>, slot 0).
    pub(crate) content: Option<Ref>,
    closed: bool,
}

impl Default for VisState {
    fn default() -> Self {
        let mut m = [0.0; 16];
        for i in 0..4 {
            m[i * 5] = 1.0;
        }
        Self {
            anchor: V2::default(),
            backface: 0,
            border: 0,
            center: V3::default(),
            composite: 0,
            interpolation: 0,
            visible: true,
            offset: [0.0; 3],
            tx: [0.0; 2],
            opacity: 1.0,
            orientation: V4 {
                w: 1.0,
                ..V4::default()
            },
            angle: 0.0,
            axis: V3 {
                z: 1.0,
                ..V3::default()
            },
            scale: V3 {
                x: 1.0,
                y: 1.0,
                z: 1.0,
            },
            size: [0.0; 2],
            transform: M4 { m },
            parent: 0,
            root_of: 0,
            children: Vec::new(),
            brush: None,
            content: None,
            closed: false,
        }
    }
}

fn visual_vts() -> [[*const c_void; SLOTS]; 1] {
    [[
        vt_ptr(&VISUAL_VT),
        vt_ptr(&CONTAINER_VT),
        vt_ptr(&SPRITE_VT),
        vt_ptr(&VISUAL_OBJ_VT),
        vt_ptr(&VISUAL_CLOSE_VT),
    ]]
}

impl Class for Visual {
    fn vt(&self) -> [*const c_void; SLOTS] {
        visual_vts()[0]
    }
    fn slot(&self, iid: &GUID) -> Option<usize> {
        let i = [
            IID_IVISUAL,
            IID_ICONTAINERVISUAL,
            IID_ISPRITEVISUAL,
            IID_ICOMPOSITIONOBJECT,
            IID_ICLOSABLE,
        ]
        .iter()
        .position(|i| i == iid)?;
        (i != 2 || self.sprite).then_some(i)
    }
    fn name(&self) -> &'static str {
        if self.sprite {
            "Windows.UI.Composition.SpriteVisual"
        } else {
            "Windows.UI.Composition.ContainerVisual"
        }
    }
}

impl HasComp for Visual {
    fn comp(&self) -> &Ref {
        &self.comp
    }
    fn close(&self) {
        let (children, brush, content) = {
            let mut s = lock(&self.st);
            s.closed = true;
            (
                std::mem::take(&mut s.children),
                s.brush.take(),
                s.content.take(),
            )
        };
        release_children(children);
        drop((brush, content));
    }
}

thread_local! {
    /// Visual references whose release is pending on this thread ([`logic::drop_flat`]).
    static RELEASING: std::cell::RefCell<Option<Vec<Ref>>> = const { std::cell::RefCell::new(None) };
}

/// Lets children go: each one's parent link is cleared first (under its own lock). The
/// references are released without recursion ([`logic::drop_flat`]): a visual released
/// here releases its own children the same way, so a tree of any depth tears down in
/// constant stack.
fn release_children(children: Vec<Ref>) {
    for c in &children {
        // SAFETY: children are Obj<Visual> slot 0 pointers.
        lock(&unsafe { of::<Visual>(c) }.d.st).parent = 0;
    }
    logic::drop_flat(children, &RELEASING);
}

/// Held across every change of the visual tree's shape that could form a cycle (an insert's
/// ancestor walk and the parent link it then stores, a target root's parent check), so two
/// threads' cross inserts (A into B, B into A) cannot both pass the walk. Taken before any
/// visual's own lock, never while one is held.
static TREE: Mutex<()> = Mutex::new(());

impl Drop for Visual {
    fn drop(&mut self) {
        let s = self.st.get_mut().unwrap_or_else(|e| e.into_inner());
        let children = std::mem::take(&mut s.children);
        release_children(children);
    }
}

/// The visual state behind slot `I` of an Obj<Visual>, and its compositor.
///
/// # Safety
/// `this` is slot I of a live Obj<Visual>.
unsafe fn vis<'a, const I: usize>(this: *mut c_void) -> &'a Visual {
    // SAFETY: the caller's contract.
    unsafe { &obj::<Visual, I>(this).d }
}

macro_rules! vis_prop {
    ($get:ident, $set:ident, $t:ty, |$s:ident| $read:expr, |$s2:ident, $v:ident| $write:expr) => {
        unsafe extern "system" fn $get(this: *mut c_void, out: *mut $t) -> HRESULT {
            // SAFETY: this is slot 0 (IVisual) of a live Obj<Visual>; out is the caller's.
            unsafe {
                let $s = lock(&vis::<0>(this).st);
                put(out, $read)
            }
        }
        unsafe extern "system" fn $set(this: *mut c_void, $v: $t) -> HRESULT {
            // SAFETY: this is slot 0 (IVisual) of a live Obj<Visual>.
            let v = unsafe { vis::<0>(this) };
            {
                let mut $s2 = lock(&v.st);
                $write;
            }
            changed(&v.comp);
            S_OK
        }
    };
}

fn sane3(v: V3) -> V3 {
    V3 {
        x: logic::sane(v.x),
        y: logic::sane(v.y),
        z: logic::sane(v.z),
    }
}

vis_prop!(v_get_anchor, v_set_anchor, V2, |s| s.anchor, |s, v| s
    .anchor =
    V2 {
        x: logic::sane(v.x),
        y: logic::sane(v.y)
    });
vis_prop!(
    v_get_backface,
    v_set_backface,
    i32,
    |s| s.backface,
    |s, v| s.backface = v
);
vis_prop!(v_get_border, v_set_border, i32, |s| s.border, |s, v| s
    .border =
    v);
vis_prop!(v_get_center, v_set_center, V3, |s| s.center, |s, v| s
    .center =
    sane3(v));
vis_prop!(
    v_get_composite,
    v_set_composite,
    i32,
    |s| s.composite,
    |s, v| s.composite = v
);
vis_prop!(
    v_get_visible,
    v_set_visible,
    u8,
    |s| s.visible as u8,
    |s, v| s.visible = v != 0
);
vis_prop!(
    v_get_offset,
    v_set_offset,
    V3,
    |s| V3 {
        x: s.offset[0],
        y: s.offset[1],
        z: s.offset[2]
    },
    |s, v| {
        let v = sane3(v);
        s.offset = [v.x, v.y, v.z]
    }
);
vis_prop!(v_get_opacity, v_set_opacity, f32, |s| s.opacity, |s, v| s
    .opacity =
    if v.is_nan() { 0.0 } else { v.clamp(0.0, 1.0) });
vis_prop!(
    v_get_orientation,
    v_set_orientation,
    V4,
    |s| s.orientation,
    |s, v| s.orientation = v
);
vis_prop!(v_get_angle, v_set_angle, f32, |s| s.angle, |s, v| s.angle =
    logic::sane(v));
vis_prop!(
    v_get_degrees,
    v_set_degrees,
    f32,
    |s| s.angle.to_degrees(),
    |s, v| s.angle = logic::sane(v).to_radians()
);
vis_prop!(v_get_axis, v_set_axis, V3, |s| s.axis, |s, v| s.axis =
    sane3(v));
vis_prop!(v_get_scale, v_set_scale, V3, |s| s.scale, |s, v| s.scale =
    sane3(v));
vis_prop!(
    v_get_size,
    v_set_size,
    V2,
    |s| V2 {
        x: s.size[0],
        y: s.size[1]
    },
    |s, v| s.size = [logic::sane_len(v.x), logic::sane_len(v.y)]
);
vis_prop!(
    v_get_transform,
    v_set_transform,
    M4,
    |s| s.transform,
    |s, v| s.transform = v
);

unsafe extern "system" fn v_get_clip(_: *mut c_void, out: *mut *mut c_void) -> HRESULT {
    // SAFETY: out is the caller's.
    unsafe { give(out, None) }
}

unsafe extern "system" fn v_set_clip(_: *mut c_void, clip: *mut c_void) -> HRESULT {
    if clip.is_null() { S_OK } else { E_NOTIMPL }
}

unsafe extern "system" fn v_get_parent(this: *mut c_void, out: *mut *mut c_void) -> HRESULT {
    // SAFETY: this is slot 0 of a live Obj<Visual>.
    let v = unsafe { vis::<0>(this) };
    let p = {
        let s = lock(&v.st);
        // SAFETY: the parent clears `parent` under this lock before its memory goes.
        (s.parent != 0)
            .then(|| unsafe { upgrade(s.parent as *const Obj<Visual>) })
            .flatten()
    };
    // SAFETY: p is slot 0 of an Obj<Visual>; IContainerVisual is slot 1; out is the caller's.
    unsafe { give(out, p.map(|p| iface(&p, 1))) }
}

#[repr(C)]
struct VisualVtbl {
    b: Insp,
    get_anchor: unsafe extern "system" fn(*mut c_void, *mut V2) -> HRESULT,
    set_anchor: unsafe extern "system" fn(*mut c_void, V2) -> HRESULT,
    get_backface: unsafe extern "system" fn(*mut c_void, *mut i32) -> HRESULT,
    set_backface: unsafe extern "system" fn(*mut c_void, i32) -> HRESULT,
    get_border: unsafe extern "system" fn(*mut c_void, *mut i32) -> HRESULT,
    set_border: unsafe extern "system" fn(*mut c_void, i32) -> HRESULT,
    get_center: unsafe extern "system" fn(*mut c_void, *mut V3) -> HRESULT,
    set_center: unsafe extern "system" fn(*mut c_void, V3) -> HRESULT,
    get_clip: OutFn,
    set_clip: InFn,
    get_composite: unsafe extern "system" fn(*mut c_void, *mut i32) -> HRESULT,
    set_composite: unsafe extern "system" fn(*mut c_void, i32) -> HRESULT,
    get_visible: unsafe extern "system" fn(*mut c_void, *mut u8) -> HRESULT,
    set_visible: unsafe extern "system" fn(*mut c_void, u8) -> HRESULT,
    get_offset: unsafe extern "system" fn(*mut c_void, *mut V3) -> HRESULT,
    set_offset: unsafe extern "system" fn(*mut c_void, V3) -> HRESULT,
    get_opacity: unsafe extern "system" fn(*mut c_void, *mut f32) -> HRESULT,
    set_opacity: unsafe extern "system" fn(*mut c_void, f32) -> HRESULT,
    get_orientation: unsafe extern "system" fn(*mut c_void, *mut V4) -> HRESULT,
    set_orientation: unsafe extern "system" fn(*mut c_void, V4) -> HRESULT,
    get_parent: OutFn,
    get_angle: unsafe extern "system" fn(*mut c_void, *mut f32) -> HRESULT,
    set_angle: unsafe extern "system" fn(*mut c_void, f32) -> HRESULT,
    get_degrees: unsafe extern "system" fn(*mut c_void, *mut f32) -> HRESULT,
    set_degrees: unsafe extern "system" fn(*mut c_void, f32) -> HRESULT,
    get_axis: unsafe extern "system" fn(*mut c_void, *mut V3) -> HRESULT,
    set_axis: unsafe extern "system" fn(*mut c_void, V3) -> HRESULT,
    get_scale: unsafe extern "system" fn(*mut c_void, *mut V3) -> HRESULT,
    set_scale: unsafe extern "system" fn(*mut c_void, V3) -> HRESULT,
    get_size: unsafe extern "system" fn(*mut c_void, *mut V2) -> HRESULT,
    set_size: unsafe extern "system" fn(*mut c_void, V2) -> HRESULT,
    get_transform: unsafe extern "system" fn(*mut c_void, *mut M4) -> HRESULT,
    set_transform: unsafe extern "system" fn(*mut c_void, M4) -> HRESULT,
}

static VISUAL_VT: VisualVtbl = VisualVtbl {
    b: insp::<Visual, 0>(),
    get_anchor: v_get_anchor,
    set_anchor: v_set_anchor,
    get_backface: v_get_backface,
    set_backface: v_set_backface,
    get_border: v_get_border,
    set_border: v_set_border,
    get_center: v_get_center,
    set_center: v_set_center,
    get_clip: v_get_clip,
    set_clip: v_set_clip,
    get_composite: v_get_composite,
    set_composite: v_set_composite,
    get_visible: v_get_visible,
    set_visible: v_set_visible,
    get_offset: v_get_offset,
    set_offset: v_set_offset,
    get_opacity: v_get_opacity,
    set_opacity: v_set_opacity,
    get_orientation: v_get_orientation,
    set_orientation: v_set_orientation,
    get_parent: v_get_parent,
    get_angle: v_get_angle,
    set_angle: v_set_angle,
    get_degrees: v_get_degrees,
    set_degrees: v_set_degrees,
    get_axis: v_get_axis,
    set_axis: v_set_axis,
    get_scale: v_get_scale,
    set_scale: v_set_scale,
    get_size: v_get_size,
    set_size: v_set_size,
    get_transform: v_get_transform,
    set_transform: v_set_transform,
};

// --- IContainerVisual

#[repr(C)]
struct ContainerVtbl {
    b: Insp,
    children: OutFn,
}

unsafe extern "system" fn cv_children(this: *mut c_void, out: *mut *mut c_void) -> HRESULT {
    // SAFETY: this is slot 1 of a live Obj<Visual>; slot 0 is one pointer before.
    unsafe {
        let v = Ref::borrowed((this as *mut *const c_void).sub(1) as *mut c_void);
        let comp = of::<Visual>(&v).d.comp.clone();
        give(out, Some(new(Collection { comp, owner: v })))
    }
}

static CONTAINER_VT: ContainerVtbl = ContainerVtbl {
    b: insp::<Visual, 1>(),
    children: cv_children,
};

// --- ISpriteVisual

#[repr(C)]
struct SpriteVtbl {
    b: Insp,
    get_brush: OutFn,
    set_brush: InFn,
}

unsafe extern "system" fn sv_get_brush(this: *mut c_void, out: *mut *mut c_void) -> HRESULT {
    // SAFETY: this is slot 2 of a live Obj<Visual>; the brush is slot 0 of an Obj<Brush>, its
    // ICompositionBrush (CompositionBrush's default interface) is slot 1; out is the caller's.
    unsafe {
        let b = lock(&vis::<2>(this).st).brush.clone();
        give(out, b.map(|b| iface(&b, 1)))
    }
}

unsafe extern "system" fn sv_set_brush(this: *mut c_void, brush: *mut c_void) -> HRESULT {
    // SAFETY: this is slot 2 of a live Obj<Visual>; brush is the caller's pointer (or null).
    let (v, b) = unsafe { (vis::<2>(this), ours(brush, &brush_vts())) };
    if !brush.is_null() && b.is_none() {
        trace!("SpriteVisual.Brush: not one of our brushes");
        return E_INVALIDARG;
    }
    let old = std::mem::replace(&mut lock(&v.st).brush, b);
    drop(old);
    changed(&v.comp);
    S_OK
}

static SPRITE_VT: SpriteVtbl = SpriteVtbl {
    b: insp::<Visual, 2>(),
    get_brush: sv_get_brush,
    set_brush: sv_set_brush,
};

static VISUAL_OBJ_VT: CompObjVtbl = comp_obj::<Visual, 3>();
static VISUAL_CLOSE_VT: ClosableVtbl = closable::<Visual, 4>();

// --- VisualCollection

struct Collection {
    comp: Ref,
    /// The container (slot 0 of an Obj<Visual>).
    owner: Ref,
}

impl Class for Collection {
    fn vt(&self) -> [*const c_void; SLOTS] {
        [vt_ptr(&COLLECTION_VT), NO, NO, NO, NO]
    }
    fn slot(&self, iid: &GUID) -> Option<usize> {
        (*iid == IID_IVISUALCOLLECTION).then_some(0)
    }
    fn name(&self) -> &'static str {
        "Windows.UI.Composition.VisualCollection"
    }
}

#[repr(C)]
struct CollectionVtbl {
    b: Insp,
    count: unsafe extern "system" fn(*mut c_void, *mut i32) -> HRESULT,
    insert_above: unsafe extern "system" fn(*mut c_void, *mut c_void, *mut c_void) -> HRESULT,
    insert_bottom: InFn,
    insert_top: InFn,
    insert_below: unsafe extern "system" fn(*mut c_void, *mut c_void, *mut c_void) -> HRESULT,
    remove: InFn,
    remove_all: VoidFn,
}

/// The collection behind `this`.
///
/// # Safety
/// `this` is slot 0 of a live Obj<Collection>.
unsafe fn coll<'a>(this: *mut c_void) -> &'a Collection {
    // SAFETY: the caller's contract.
    unsafe { &obj::<Collection, 0>(this).d }
}

unsafe extern "system" fn vc_count(this: *mut c_void, out: *mut i32) -> HRESULT {
    // SAFETY: this is slot 0 of an Obj<Collection>; owner is an Obj<Visual>; out the caller's.
    unsafe {
        let n = lock(&of::<Visual>(&coll(this).owner).d.st).children.len();
        put(out, n as i32)
    }
}

/// Inserts `child` (an `Obj<Visual>` of `comp` without a parent or root) into `owner` at `at`.
/// Shared by `VisualCollection` and `IDCompositionVisual::AddVisual`.
pub(crate) fn insert_visual(comp: &Ref, owner: &Ref, child: Ref, at: Insert<usize>) -> HRESULT {
    let owner_addr = owner.addr();
    // visuals of another compositor are refused (Windows: E_INVALIDARG)
    // SAFETY: child is slot 0 of an Obj<Visual>.
    if unsafe { of::<Visual>(&child) }.d.comp.addr() != comp.addr() {
        return E_INVALIDARG;
    }
    let tree = lock(&TREE);
    // a visual cannot become its own ancestor (logic::would_cycle, walked here with counted
    // references so that no ancestor goes away during the walk)
    let mut cur = Some(owner.clone());
    let mut steps = 0;
    while let Some(v) = cur {
        if v.addr() == child.addr() || steps > logic::MAX_DEPTH {
            return E_INVALIDARG;
        }
        steps += 1;
        // SAFETY: v is slot 0 of an Obj<Visual>; its parent clears `parent` under this lock
        // before its memory goes.
        cur = {
            // SAFETY: as above.
            let s = lock(&unsafe { of::<Visual>(&v) }.d.st);
            (s.parent != 0)
                // SAFETY: as above.
                .then(|| unsafe { upgrade(s.parent as *const Obj<Visual>) })
                .flatten()
        };
    }
    // SAFETY: child is slot 0 of an Obj<Visual>.
    let co = unsafe { of::<Visual>(&child) };
    {
        let mut s = lock(&co.d.st);
        if s.parent != 0 || s.root_of != 0 || s.closed {
            return E_INVALIDARG;
        }
        s.parent = owner_addr;
    }
    // SAFETY: owner is slot 0 of an Obj<Visual>.
    let oo = unsafe { of::<Visual>(owner) };
    let ok = {
        let mut s = lock(&oo.d.st);
        let keys: Vec<usize> = s.children.iter().map(Ref::addr).collect();
        match logic::insert_index(&keys, at) {
            Some(i) if !s.closed => {
                s.children.insert(i, child.clone());
                true
            }
            _ => false,
        }
    };
    if !ok {
        lock(&co.d.st).parent = 0;
        return E_INVALIDARG;
    }
    drop(tree);
    changed(comp);
    S_OK
}

/// Removes `child` from `owner`'s child list (`E_INVALIDARG` if not present).
pub(crate) fn remove_visual(comp: &Ref, owner: &Ref, child: &Ref) -> HRESULT {
    let gone = {
        // SAFETY: owner is slot 0 of an Obj<Visual>.
        let mut s = lock(&unsafe { of::<Visual>(owner) }.d.st);
        let i = s.children.iter().position(|r| r.addr() == child.addr());
        i.map(|i| s.children.remove(i))
    };
    match gone {
        Some(g) => {
            release_children(vec![g]);
            changed(comp);
            S_OK
        }
        None => E_INVALIDARG,
    }
}

/// Removes all children of `owner`.
pub(crate) fn remove_all_visuals(comp: &Ref, owner: &Ref) {
    // SAFETY: owner is slot 0 of an Obj<Visual>.
    let all = std::mem::take(&mut lock(&unsafe { of::<Visual>(owner) }.d.st).children);
    release_children(all);
    changed(comp);
}

/// Inserts `child` (an IVisual of ours without a parent) at `at`.
fn insert(c: &Collection, child: *mut c_void, at: Insert<*mut c_void>) -> HRESULT {
    // SAFETY: child is the caller's interface pointer (or null).
    let Some(child) = (unsafe { ours(child, &visual_vts()) }) else {
        return E_INVALIDARG;
    };
    let at = match at {
        Insert::Above(s) | Insert::Below(s) => {
            // SAFETY: s is the caller's interface pointer (or null).
            let Some(s) = (unsafe { ours(s, &visual_vts()) }) else {
                return E_INVALIDARG;
            };
            // a sibling of another compositor cannot be in this collection either
            // SAFETY: s is slot 0 of an Obj<Visual> (checked by `ours`).
            if unsafe { of::<Visual>(&s) }.d.comp.addr() != c.comp.addr() {
                return E_INVALIDARG;
            }
            if matches!(at, Insert::Above(_)) {
                Insert::Above(s.addr())
            } else {
                Insert::Below(s.addr())
            }
        }
        Insert::Top => Insert::Top,
        Insert::Bottom => Insert::Bottom,
    };
    insert_visual(&c.comp, &c.owner, child, at)
}

unsafe extern "system" fn vc_above(
    this: *mut c_void,
    child: *mut c_void,
    sibling: *mut c_void,
) -> HRESULT {
    // SAFETY: this is slot 0 of an Obj<Collection>.
    insert(unsafe { coll(this) }, child, Insert::Above(sibling))
}
unsafe extern "system" fn vc_below(
    this: *mut c_void,
    child: *mut c_void,
    sibling: *mut c_void,
) -> HRESULT {
    // SAFETY: this is slot 0 of an Obj<Collection>.
    insert(unsafe { coll(this) }, child, Insert::Below(sibling))
}
unsafe extern "system" fn vc_top(this: *mut c_void, child: *mut c_void) -> HRESULT {
    // SAFETY: this is slot 0 of an Obj<Collection>.
    insert(unsafe { coll(this) }, child, Insert::Top)
}
unsafe extern "system" fn vc_bottom(this: *mut c_void, child: *mut c_void) -> HRESULT {
    // SAFETY: this is slot 0 of an Obj<Collection>.
    insert(unsafe { coll(this) }, child, Insert::Bottom)
}

unsafe extern "system" fn vc_remove(this: *mut c_void, child: *mut c_void) -> HRESULT {
    // SAFETY: this is slot 0 of an Obj<Collection>; child the caller's pointer (or null).
    let (c, child) = unsafe { (coll(this), ours(child, &visual_vts())) };
    let Some(child) = child else {
        return E_INVALIDARG;
    };
    remove_visual(&c.comp, &c.owner, &child)
}

unsafe extern "system" fn vc_remove_all(this: *mut c_void) -> HRESULT {
    // SAFETY: this is slot 0 of an Obj<Collection>.
    let c = unsafe { coll(this) };
    remove_all_visuals(&c.comp, &c.owner);
    S_OK
}

static COLLECTION_VT: CollectionVtbl = CollectionVtbl {
    b: insp::<Collection, 0>(),
    count: vc_count,
    insert_above: vc_above,
    insert_bottom: vc_bottom,
    insert_top: vc_top,
    insert_below: vc_below,
    remove: vc_remove,
    remove_all: vc_remove_all,
};

// ---------------------------------------------------------------------------------------
// CompositionColorBrush, CompositionSurfaceBrush

#[derive(Clone, Copy, PartialEq, Eq)]
enum BrushKind {
    Color,
    Surface,
}

struct Brush {
    comp: Ref,
    kind: BrushKind,
    st: Mutex<BrushState>,
}

struct BrushState {
    color: Color,
    surface: Option<Ref>,
    stretch: Stretch,
    h: f32,
    v: f32,
    interpolation: i32,
}

impl Default for BrushState {
    fn default() -> Self {
        Self {
            color: Color::default(),
            surface: None,
            stretch: Stretch::Fill,
            h: 0.5,
            v: 0.5,
            interpolation: 1,
        }
    }
}

fn brush_vts() -> [[*const c_void; SLOTS]; 2] {
    [
        [
            vt_ptr(&COLOR_BRUSH_VT),
            vt_ptr(&BRUSH_VT),
            vt_ptr(&BRUSH_OBJ_VT),
            vt_ptr(&BRUSH_CLOSE_VT),
            NO,
        ],
        [
            vt_ptr(&SURFACE_BRUSH_VT),
            vt_ptr(&BRUSH_VT),
            vt_ptr(&BRUSH_OBJ_VT),
            vt_ptr(&BRUSH_CLOSE_VT),
            NO,
        ],
    ]
}

impl Class for Brush {
    fn vt(&self) -> [*const c_void; SLOTS] {
        brush_vts()[(self.kind == BrushKind::Surface) as usize]
    }
    fn slot(&self, iid: &GUID) -> Option<usize> {
        let first = match self.kind {
            BrushKind::Color => IID_ICOMPOSITIONCOLORBRUSH,
            BrushKind::Surface => IID_ICOMPOSITIONSURFACEBRUSH,
        };
        [
            first,
            IID_ICOMPOSITIONBRUSH,
            IID_ICOMPOSITIONOBJECT,
            IID_ICLOSABLE,
        ]
        .iter()
        .position(|i| i == iid)
    }
    fn name(&self) -> &'static str {
        match self.kind {
            BrushKind::Color => "Windows.UI.Composition.CompositionColorBrush",
            BrushKind::Surface => "Windows.UI.Composition.CompositionSurfaceBrush",
        }
    }
}

impl HasComp for Brush {
    fn comp(&self) -> &Ref {
        &self.comp
    }
    fn close(&self) {
        let s = lock(&self.st).surface.take();
        drop(s);
    }
}

/// The brush behind slot 0 of an Obj<Brush>.
///
/// # Safety
/// `this` is slot 0 of a live Obj<Brush>.
unsafe fn brush<'a>(this: *mut c_void) -> &'a Brush {
    // SAFETY: the caller's contract.
    unsafe { &obj::<Brush, 0>(this).d }
}

macro_rules! brush_prop {
    ($get:ident, $set:ident, $t:ty, |$s:ident| $read:expr, |$s2:ident, $v:ident| $write:expr) => {
        unsafe extern "system" fn $get(this: *mut c_void, out: *mut $t) -> HRESULT {
            // SAFETY: this is slot 0 of a live Obj<Brush>; out is the caller's.
            unsafe {
                let $s = lock(&brush(this).st);
                put(out, $read)
            }
        }
        unsafe extern "system" fn $set(this: *mut c_void, $v: $t) -> HRESULT {
            // SAFETY: this is slot 0 of a live Obj<Brush>.
            let b = unsafe { brush(this) };
            {
                let mut $s2 = lock(&b.st);
                $write;
            }
            changed(&b.comp);
            S_OK
        }
    };
}

brush_prop!(cb_get_color, cb_set_color, Color, |s| s.color, |s, v| s
    .color =
    v);
brush_prop!(
    sb_get_interp,
    sb_set_interp,
    i32,
    |s| s.interpolation,
    |s, v| s.interpolation = v
);
brush_prop!(sb_get_h, sb_set_h, f32, |s| s.h, |s, v| s.h =
    logic::sane(v));
brush_prop!(sb_get_v, sb_set_v, f32, |s| s.v, |s, v| s.v =
    logic::sane(v));

unsafe extern "system" fn sb_get_stretch(this: *mut c_void, out: *mut i32) -> HRESULT {
    // SAFETY: this is slot 0 of a live Obj<Brush>; out is the caller's.
    unsafe { put(out, lock(&brush(this).st).stretch.raw()) }
}

unsafe extern "system" fn sb_set_stretch(this: *mut c_void, v: i32) -> HRESULT {
    let Some(st) = Stretch::from_raw(v) else {
        return E_INVALIDARG;
    };
    // SAFETY: this is slot 0 of a live Obj<Brush>.
    let b = unsafe { brush(this) };
    lock(&b.st).stretch = st;
    changed(&b.comp);
    S_OK
}

unsafe extern "system" fn sb_get_surface(this: *mut c_void, out: *mut *mut c_void) -> HRESULT {
    // SAFETY: this is slot 0 of a live Obj<Brush>; out is the caller's.
    unsafe { give(out, lock(&brush(this).st).surface.clone()) }
}

unsafe extern "system" fn sb_set_surface(this: *mut c_void, surface: *mut c_void) -> HRESULT {
    // SAFETY: this is slot 0 of a live Obj<Brush>; surface is the caller's pointer (or null).
    let (b, s) = unsafe {
        (
            brush(this),
            (!surface.is_null()).then(|| Ref::borrowed(surface)),
        )
    };
    let old = std::mem::replace(&mut lock(&b.st).surface, s);
    drop(old);
    changed(&b.comp);
    S_OK
}

#[repr(C)]
struct ColorBrushVtbl {
    b: Insp,
    get_color: unsafe extern "system" fn(*mut c_void, *mut Color) -> HRESULT,
    set_color: unsafe extern "system" fn(*mut c_void, Color) -> HRESULT,
}

static COLOR_BRUSH_VT: ColorBrushVtbl = ColorBrushVtbl {
    b: insp::<Brush, 0>(),
    get_color: cb_get_color,
    set_color: cb_set_color,
};

#[repr(C)]
struct SurfaceBrushVtbl {
    b: Insp,
    get_interp: unsafe extern "system" fn(*mut c_void, *mut i32) -> HRESULT,
    set_interp: unsafe extern "system" fn(*mut c_void, i32) -> HRESULT,
    get_h: unsafe extern "system" fn(*mut c_void, *mut f32) -> HRESULT,
    set_h: unsafe extern "system" fn(*mut c_void, f32) -> HRESULT,
    get_stretch: unsafe extern "system" fn(*mut c_void, *mut i32) -> HRESULT,
    set_stretch: unsafe extern "system" fn(*mut c_void, i32) -> HRESULT,
    get_surface: OutFn,
    set_surface: InFn,
    get_v: unsafe extern "system" fn(*mut c_void, *mut f32) -> HRESULT,
    set_v: unsafe extern "system" fn(*mut c_void, f32) -> HRESULT,
}

static SURFACE_BRUSH_VT: SurfaceBrushVtbl = SurfaceBrushVtbl {
    b: insp::<Brush, 0>(),
    get_interp: sb_get_interp,
    set_interp: sb_set_interp,
    get_h: sb_get_h,
    set_h: sb_set_h,
    get_stretch: sb_get_stretch,
    set_stretch: sb_set_stretch,
    get_surface: sb_get_surface,
    set_surface: sb_set_surface,
    get_v: sb_get_v,
    set_v: sb_set_v,
};

#[repr(C)]
struct BrushVtbl {
    b: Insp,
}

static BRUSH_VT: BrushVtbl = BrushVtbl {
    b: insp::<Brush, 1>(),
};
static BRUSH_OBJ_VT: CompObjVtbl = comp_obj::<Brush, 2>();
static BRUSH_CLOSE_VT: ClosableVtbl = closable::<Brush, 3>();

// ---------------------------------------------------------------------------------------
// The swap-chain surface (ICompositorInterop::CreateCompositionSurfaceForSwapChain)

struct Surface {
    _comp: Ref,
    /// IVmmCompositionSwapChain of the swap chain.
    chain: Ref,
    /// IDXGISwapChain1 of the same swap chain (its size).
    dxgi: Ref,
}

#[repr(C)]
struct SurfaceVtbl {
    b: Insp,
}

static SURFACE_VT: SurfaceVtbl = SurfaceVtbl {
    b: insp::<Surface, 0>(),
};

const SURFACE_VTS: [*const c_void; SLOTS] =
    [(&SURFACE_VT as *const SurfaceVtbl).cast(), NO, NO, NO, NO];

impl Class for Surface {
    fn vt(&self) -> [*const c_void; SLOTS] {
        SURFACE_VTS
    }
    fn slot(&self, iid: &GUID) -> Option<usize> {
        (*iid == IID_ICOMPOSITIONSURFACE).then_some(0)
    }
    fn name(&self) -> &'static str {
        // no projected class: CsWinRT uses the static type (ICompositionSurface)
        ""
    }
}

// ---------------------------------------------------------------------------------------
// DesktopWindowTarget

pub(crate) struct Target {
    comp: Ref,
    hwnd: isize,
    topmost: bool,
    closed: AtomicBool,
    st: Mutex<TargetState>,
}

#[derive(Default)]
struct TargetState {
    root: Option<Ref>,
}

impl Class for Target {
    fn vt(&self) -> [*const c_void; SLOTS] {
        [
            vt_ptr(&DESKTOP_TARGET_VT),
            vt_ptr(&TARGET_VT),
            vt_ptr(&TARGET_OBJ_VT),
            vt_ptr(&TARGET_CLOSE_VT),
            NO,
        ]
    }
    fn slot(&self, iid: &GUID) -> Option<usize> {
        [
            IID_IDESKTOPWINDOWTARGET,
            IID_ICOMPOSITIONTARGET,
            IID_ICOMPOSITIONOBJECT,
            IID_ICLOSABLE,
        ]
        .iter()
        .position(|i| i == iid)
    }
    fn name(&self) -> &'static str {
        "Windows.UI.Composition.Desktop.DesktopWindowTarget"
    }
}

impl HasComp for Target {
    fn comp(&self) -> &Ref {
        &self.comp
    }
    fn close(&self) {
        if !self.closed.swap(true, Ordering::AcqRel)
            && let Some(s) = lock(&COMPOSED).as_mut()
        {
            s.remove(&self.hwnd);
        }
        let root = lock(&self.st).root.take();
        if let Some(r) = root.as_ref() {
            // SAFETY: a root is slot 0 of an Obj<Visual>.
            let mut s = lock(&unsafe { of::<Visual>(r) }.d.st);
            s.root_of = s.root_of.saturating_sub(1);
        }
    }
}

impl Drop for Target {
    fn drop(&mut self) {
        self.close();
        // the registered address is the Obj's: d sits after the vtables and the count
        let me = self as *const Target as usize - std::mem::offset_of!(Obj<Target>, d);
        // SAFETY: comp is slot 0 of an Obj<Compositor>.
        lock(&unsafe { of::<Compositor>(&self.comp) }.d.st)
            .targets
            .retain(|&t| t != me);
        // SAFETY: as above.
        let c = unsafe { of::<Compositor>(&self.comp) };
        if c.d.explicit {
            // no commit may follow: the window's swap chains are let go now
            let gone: Vec<Ref> = {
                let mut st = lock(&c.d.st);
                let keys = logic::shown_in(&st.shown, self.hwnd);
                keys.into_iter()
                    .filter_map(|k| {
                        st.shown.remove(&k);
                        st.chains.remove(&k)
                    })
                    .collect()
            };
            for chain in &gone {
                set_target(chain, None);
            }
        }
        changed(&self.comp);
    }
}

#[repr(C)]
struct DesktopTargetVtbl {
    b: Insp,
    topmost: unsafe extern "system" fn(*mut c_void, *mut u8) -> HRESULT,
}

unsafe extern "system" fn dt_topmost(this: *mut c_void, out: *mut u8) -> HRESULT {
    // SAFETY: this is slot 0 of a live Obj<Target>; out is the caller's.
    unsafe { put(out, obj::<Target, 0>(this).d.topmost as u8) }
}

static DESKTOP_TARGET_VT: DesktopTargetVtbl = DesktopTargetVtbl {
    b: insp::<Target, 0>(),
    topmost: dt_topmost,
};

#[repr(C)]
struct TargetVtbl {
    b: Insp,
    get_root: OutFn,
    set_root: InFn,
}

unsafe extern "system" fn t_get_root(this: *mut c_void, out: *mut *mut c_void) -> HRESULT {
    // SAFETY: this is slot 1 of a live Obj<Target>; a root is slot 0 (IVisual) of an
    // Obj<Visual>, Visual's default interface; out is the caller's.
    unsafe { give(out, lock(&obj::<Target, 1>(this).d.st).root.clone()) }
}

/// Sets `t`'s root visual (refuses visuals of another compositor or that already have a
/// parent). Shared by `ICompositionTarget::put_Root` and `IDCompositionTarget::SetRoot`.
pub(crate) fn set_target_root(t: &Target, r: Option<Ref>) -> HRESULT {
    if t.closed.load(Ordering::Acquire) {
        return RO_E_CLOSED;
    }
    if let Some(r) = r.as_ref() {
        // SAFETY: r is slot 0 of an Obj<Visual>.
        let v = unsafe { of::<Visual>(r) };
        // a visual of another compositor (Windows: E_INVALIDARG)
        if v.d.comp.addr() != t.comp.addr() {
            return E_INVALIDARG;
        }
        // under TREE: an insert making it a child cannot slip between check and mark
        let _tree = lock(&TREE);
        let mut s = lock(&v.d.st);
        if s.parent != 0 {
            return E_INVALIDARG;
        }
        s.root_of += 1;
    }
    trace!("Target.Root = {:#x}", r.as_ref().map_or(0, Ref::addr));
    let old = std::mem::replace(&mut lock(&t.st).root, r);
    if let Some(o) = old.as_ref() {
        // SAFETY: a root is slot 0 of an Obj<Visual>.
        let mut s = lock(&unsafe { of::<Visual>(o) }.d.st);
        s.root_of = s.root_of.saturating_sub(1);
    }
    drop(old);
    changed(&t.comp);
    S_OK
}

unsafe extern "system" fn t_set_root(this: *mut c_void, root: *mut c_void) -> HRESULT {
    // SAFETY: this is slot 1 of a live Obj<Target>; root is the caller's pointer (or null).
    let (t, r) = unsafe { (&obj::<Target, 1>(this).d, ours(root, &visual_vts())) };
    if !root.is_null() && r.is_none() {
        return E_INVALIDARG;
    }
    set_target_root(t, r)
}

static TARGET_VT: TargetVtbl = TargetVtbl {
    b: insp::<Target, 1>(),
    get_root: t_get_root,
    set_root: t_set_root,
};
static TARGET_OBJ_VT: CompObjVtbl = comp_obj::<Target, 2>();
static TARGET_CLOSE_VT: ClosableVtbl = closable::<Target, 3>();

// ---------------------------------------------------------------------------------------
// Activation factories and exports

struct Factory {
    kind: logic::Factory,
}

impl Class for Factory {
    fn vt(&self) -> [*const c_void; SLOTS] {
        [vt_ptr(&FACTORY_VT), NO, NO, NO, NO]
    }
    fn slot(&self, iid: &GUID) -> Option<usize> {
        (*iid == IID_IACTIVATIONFACTORY).then_some(0)
    }
    fn name(&self) -> &'static str {
        match self.kind {
            logic::Factory::Controller => "Windows.UI.Composition.Core.CompositorController",
            logic::Factory::Compositor => "Windows.UI.Composition.Compositor",
        }
    }
}

#[repr(C)]
struct FactoryVtbl {
    b: Insp,
    activate: OutFn,
}

unsafe extern "system" fn f_activate(this: *mut c_void, out: *mut *mut c_void) -> HRESULT {
    // SAFETY: this is slot 0 of a live Obj<Factory>.
    let kind = unsafe { obj::<Factory, 0>(this) }.d.kind;
    let r = match kind {
        logic::Factory::Controller => new_controller(),
        logic::Factory::Compositor => new_compositor(),
    };
    // SAFETY: out is the caller's.
    unsafe { give(out, Some(r)) }
}

static FACTORY_VT: FactoryVtbl = FactoryVtbl {
    b: insp::<Factory, 0>(),
    activate: f_activate,
};

type GetFactory = unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> HRESULT;

/// # Safety
/// `class` is an HSTRING (or null); `out` is null or writable.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn DllGetActivationFactory(
    class: *mut c_void,
    out: *mut *mut c_void,
) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }
    let mut n = 0u32;
    let name: &[u16] = match combase() {
        Some(c) => {
            // SAFETY: class is an HSTRING (the caller's contract); the buffer lives as long as
            // the string, which outlives this call.
            let p = unsafe { (c.raw_buffer)(class, &mut n) };
            if p.is_null() {
                &[]
            } else {
                // SAFETY: n UTF-16 units at p (WindowsGetStringRawBuffer's contract).
                unsafe { std::slice::from_raw_parts(p, n as usize) }
            }
        }
        None => &[],
    };
    static CF: OnceLock<Ref> = OnceLock::new();
    static PF: OnceLock<Ref> = OnceLock::new();
    let f = match logic::factory_for(name) {
        Some(k @ logic::Factory::Controller) => CF.get_or_init(|| new(Factory { kind: k })).clone(),
        Some(k @ logic::Factory::Compositor) => PF.get_or_init(|| new(Factory { kind: k })).clone(),
        None => {
            trace!(
                "DllGetActivationFactory({}): Wine's",
                String::from_utf16_lossy(name)
            );
            // SAFETY: Wine's DllGetActivationFactory has this signature.
            return match unsafe { proc::<GetFactory>("dcomp_wine.dll", c"DllGetActivationFactory") }
            {
                // SAFETY: the arguments as this function received them.
                Some(g) => unsafe { g(class, out) },
                None => {
                    // SAFETY: out checked non-null.
                    unsafe { *out = null_mut() };
                    REGDB_E_CLASSNOTREG
                }
            };
        }
    };
    trace!(
        "DllGetActivationFactory({})",
        String::from_utf16_lossy(name)
    );
    // SAFETY: out checked non-null.
    unsafe { give(out, Some(f)) }
}

#[unsafe(no_mangle)]
pub extern "system" fn DllCanUnloadNow() -> HRESULT {
    S_FALSE
}

#[link(name = "user32")]
unsafe extern "system" {
    fn DestroyWindow(h: HWND) -> i32;
}

const _: () = {
    assert!(std::mem::size_of::<Color>() == 4);
    assert!(std::mem::size_of::<V2>() == 8);
    assert!(std::mem::size_of::<SwapChainDesc1>() == 48);
    assert!(std::mem::size_of::<CompositorVtbl>() == 30 * 8);
    assert!(std::mem::size_of::<VisualVtbl>() == 39 * 8);
    assert!(std::mem::offset_of!(VisualVtbl, get_size) == 35 * 8);
    assert!(std::mem::offset_of!(CompositorVtbl, sprite) == 22 * 8);
    assert!(std::mem::offset_of!(SurfaceBrushVtbl, set_v) == 15 * 8);
    assert!(std::mem::size_of::<SurfaceBrushVtbl>() == 16 * 8);
    assert!(std::mem::size_of::<ControllerVtbl>() == 11 * 8);
    assert!(std::mem::size_of::<SwapChain1Vtbl>() == 19 * 8);
    let _ = std::mem::size_of::<Placement>();
};

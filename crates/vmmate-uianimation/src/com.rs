//! The COM objects and exports (Windows targets). Each object is an `Obj<T>`: up to two
//! interface pointers (vtables), a reference count, the class's data. Interface slot 0 also
//! answers IUnknown and IAgileObject: every class is free-threaded (threading(both)).
//!
//! A manager's state is one `Core` behind a mutex: the `logic::Engine` and, per variable and
//! storyboard, the COM side (the object's address, its tag, handlers, the references it keeps).
//! App code never runs under that mutex: handlers are called after it is released, and every
//! reference taken out of the state is released after it (`Core::with`'s trash). The one
//! exception is an app's IUIAnimationInterpolator, which the engine evaluates as part of the
//! time line: a call back into the same manager from it answers UI_E_ILLEGAL_REENTRANCY, and an
//! app object released while a manager's state is held (a curve's interpolator the engine drops,
//! a storyboard or variable going away) is released once the thread holds none (`guard`;
//! review app-v7 M2).

use crate::guard;
use crate::logic::{self, BoardStatus, Decision, Def, Engine, Event, NewTransition, Spec};
use crate::sys::*;
use std::collections::HashMap;
use std::ffi::c_void;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicU32, Ordering, fence};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Weak};

// ---------------------------------------------------------------------------------------
// Foreign COM pointers

#[repr(C)]
struct UnkVtbl {
    qi: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
}

/// An owned reference to a COM object: Release on drop.
struct Ref(*mut c_void);

// SAFETY: the Windows Animation Manager is free-threaded: the app objects it is handed
// (handlers, comparisons, interpolators, tag objects) are called from the thread that updates
// the manager, the timer's frame thread among them, as on Windows; this DLL's own objects have
// atomic reference counts and their state behind mutexes.
unsafe impl Send for Ref {}
// SAFETY: as Send.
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

    /// A new reference to `p`, or None for null.
    ///
    /// # Safety
    /// `p` is null or a live COM interface pointer.
    unsafe fn opt(p: *mut c_void) -> Option<Ref> {
        // SAFETY: the caller's contract.
        (!p.is_null()).then(|| unsafe { Ref::borrowed(p) })
    }

    fn into_raw(self) -> *mut c_void {
        let p = self.0;
        std::mem::forget(self);
        p
    }

    /// The object's vtable, read as `V`.
    ///
    /// # Safety
    /// The interface this Ref holds has a vtable laid out as `V`.
    unsafe fn vt<V>(&self) -> &V {
        // SAFETY: the caller's contract; the Ref keeps the object (and its vtable) alive.
        unsafe { &**(self.0 as *const *const V) }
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
        let p = self.0;
        // App code (the object's Release) runs once no manager state is held on this thread.
        guard::run_or_defer(move || {
            // SAFETY: the reference this Ref held, given back once.
            unsafe { ((**(p as *mut *const UnkVtbl)).release)(p) };
        });
    }
}

/// The canonical IUnknown address of `p` (COM identity; 0 for null).
///
/// # Safety
/// `p` is null or a live COM interface pointer.
unsafe fn identity(p: *mut c_void) -> Option<Ref> {
    if p.is_null() {
        return None;
    }
    let mut u = null_mut();
    // SAFETY: p is a live COM pointer (the caller's contract); u is writable.
    let hr = unsafe { ((**(p as *mut *const UnkVtbl)).qi)(p, &IID_IUNKNOWN, &mut u) };
    if hr < 0 || u.is_null() {
        // SAFETY: as above.
        return Some(unsafe { Ref::borrowed(p) });
    }
    Some(Ref(u))
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

// The app interfaces called here.

type VoidFn = unsafe extern "system" fn(*mut c_void) -> HRESULT;

#[repr(C)]
struct ManagerHandlerVtbl {
    u: UnkVtbl,
    /// OnManagerStatusChanged / OnTimerClientStatusChanged: (new, previous).
    changed: unsafe extern "system" fn(*mut c_void, i32, i32) -> HRESULT,
}

#[repr(C)]
struct VarHandlerVtbl {
    u: UnkVtbl,
    changed: unsafe extern "system" fn(*mut c_void, *mut c_void, *mut c_void, f64, f64) -> HRESULT,
}

#[repr(C)]
struct VarIntHandlerVtbl {
    u: UnkVtbl,
    changed: unsafe extern "system" fn(*mut c_void, *mut c_void, *mut c_void, i32, i32) -> HRESULT,
}

#[repr(C)]
struct BoardHandlerVtbl {
    u: UnkVtbl,
    status: unsafe extern "system" fn(*mut c_void, *mut c_void, i32, i32) -> HRESULT,
    updated: unsafe extern "system" fn(*mut c_void, *mut c_void) -> HRESULT,
}

#[repr(C)]
struct ComparisonVtbl {
    u: UnkVtbl,
    has_priority: unsafe extern "system" fn(*mut c_void, *mut c_void, *mut c_void, i32) -> HRESULT,
}

#[repr(C)]
struct InterpolatorVtbl {
    u: UnkVtbl,
    set_initial: unsafe extern "system" fn(*mut c_void, f64, f64) -> HRESULT,
    set_duration: unsafe extern "system" fn(*mut c_void, f64) -> HRESULT,
    get_duration: unsafe extern "system" fn(*mut c_void, *mut f64) -> HRESULT,
    get_final: unsafe extern "system" fn(*mut c_void, *mut f64) -> HRESULT,
    value: unsafe extern "system" fn(*mut c_void, f64, *mut f64) -> HRESULT,
    velocity: unsafe extern "system" fn(*mut c_void, f64, *mut f64) -> HRESULT,
    dependencies: unsafe extern "system" fn(*mut c_void, *mut i32, *mut i32, *mut i32) -> HRESULT,
}

#[repr(C)]
struct TimerEventsVtbl {
    u: UnkVtbl,
    pre: VoidFn,
    post: VoidFn,
    too_slow: unsafe extern "system" fn(*mut c_void, u32) -> HRESULT,
}

// ---------------------------------------------------------------------------------------
// This DLL's objects

#[repr(C)]
struct Obj<T> {
    vt: [*const c_void; 2],
    refs: AtomicU32,
    d: T,
}

trait Class: Sized + 'static {
    /// The vtables of interface slots 0 and 1 (null: no slot 1).
    fn vt() -> [*const c_void; 2];
    /// The slot answering `iid` (IUnknown and IAgileObject: slot 0).
    fn slot(iid: &GUID) -> Option<usize>;
}

/// A new object (one reference: its slot 0 interface).
fn new<T: Class>(d: T) -> Ref {
    let b = Box::new(Obj {
        vt: T::vt(),
        refs: AtomicU32::new(1),
        d,
    });
    Ref(Box::into_raw(b).cast())
}

/// The data of the object behind interface slot `I`'s pointer.
///
/// # Safety
/// `this` is slot `I` of a live `Obj<T>`.
unsafe fn data<'a, T, const I: usize>(this: *mut c_void) -> &'a T {
    // SAFETY: slot I is the I-th pointer of the object (the caller's contract).
    unsafe { &(*((this as *mut *const c_void).sub(I) as *const Obj<T>)).d }
}

/// Whether `p` is slot 0 of one of this DLL's `T` objects.
fn is<T: Class>(p: *mut c_void) -> bool {
    // SAFETY: a non-null interface pointer starts with its vtable pointer.
    !p.is_null() && unsafe { *(p as *const *const c_void) } == T::vt()[0]
}

/// A new reference to the `T` object at `p` (slot 0), unless its last reference is gone and
/// it is being destroyed.
///
/// # Safety
/// `p` points at an `Obj<T>` whose memory is valid (its destructor has not finished).
unsafe fn try_ref<T>(p: *mut c_void) -> Option<Ref> {
    // SAFETY: the caller's contract.
    let o = unsafe { &*(p as *const Obj<T>) };
    let mut n = o.refs.load(Ordering::Relaxed);
    loop {
        if n == 0 {
            return None;
        }
        match o
            .refs
            .compare_exchange_weak(n, n + 1, Ordering::Acquire, Ordering::Relaxed)
        {
            Ok(_) => return Some(Ref(p)),
            Err(x) => n = x,
        }
    }
}

type QiFn = unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT;
type RefFn = unsafe extern "system" fn(*mut c_void) -> u32;

#[repr(C)]
struct Unk {
    qi: QiFn,
    add_ref: RefFn,
    release: RefFn,
}

unsafe extern "system" fn qi<T: Class, const I: usize>(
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
        let iid = &*iid;
        let slot = if *iid == IID_IUNKNOWN || *iid == IID_IAGILEOBJECT {
            Some(0)
        } else {
            T::slot(iid)
        };
        match slot {
            Some(s) => {
                (*(base as *const Obj<T>))
                    .refs
                    .fetch_add(1, Ordering::Relaxed);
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
    let o = unsafe { &*((this as *mut *const c_void).sub(I) as *const Obj<T>) };
    o.refs.fetch_add(1, Ordering::Relaxed) + 1
}

unsafe extern "system" fn release<T: 'static, const I: usize>(this: *mut c_void) -> u32 {
    // SAFETY: this is slot I of a live Obj<T> made by `new` (a Box); the last reference frees it.
    unsafe {
        let o = (this as *mut *const c_void).sub(I) as *mut Obj<T>;
        let n = (*o).refs.fetch_sub(1, Ordering::Release) - 1;
        if n == 0 {
            fence(Ordering::Acquire);
            // While this thread holds manager state the object's teardown (Variable/Board drop)
            // is deferred and its slot stays in st.vars/st.boards until then: the memory must
            // outlive that slot, so the free is deferred too (refs is 0, so try_ref on the slot
            // answers None meanwhile).
            if guard::holding_any() {
                let p = o as usize;
                // SAFETY: the last reference is gone; nothing else frees the box.
                guard::run_or_defer(move || drop(Box::from_raw(p as *mut Obj<T>)));
            } else {
                drop(Box::from_raw(o));
            }
        }
        n
    }
}

const fn unk<T: Class, const I: usize>() -> Unk {
    Unk {
        qi: qi::<T, I>,
        add_ref: add_ref::<T, I>,
        release: release::<T, I>,
    }
}

fn vt_ptr<V>(v: &'static V) -> *const c_void {
    (v as *const V).cast()
}

/// Writes `r` (given away) to `*out`.
///
/// # Safety
/// `out` is null or writable.
unsafe fn give(out: *mut *mut c_void, r: Option<Ref>) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }
    // SAFETY: checked non-null; writable (caller's contract).
    unsafe { *out = r.map_or(null_mut(), Ref::into_raw) };
    S_OK
}

/// # Safety
/// `out` is null or writable.
unsafe fn put<T>(out: *mut T, v: T) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }
    // SAFETY: checked non-null; writable (caller's contract).
    unsafe { *out = v };
    S_OK
}

fn hr<T>(r: Result<T, HRESULT>) -> HRESULT {
    match r {
        Ok(_) => S_OK,
        Err(h) => h,
    }
}

// ---------------------------------------------------------------------------------------
// The manager's state

type Tag = (Option<Ref>, u32);

#[derive(Default)]
struct VarSlot {
    obj: usize,
    tag: Option<Tag>,
    change: Option<Ref>,
    int_change: Option<Ref>,
}

#[derive(Default)]
struct BoardSlot {
    obj: usize,
    /// The storyboard itself while it is scheduled or playing (the manager keeps it alive).
    keep: Option<Ref>,
    tag: Option<Tag>,
    handler: Option<Ref>,
    /// The variables and transitions added to it.
    refs: Vec<Ref>,
}

#[derive(Default)]
struct St {
    eng: Engine,
    vars: HashMap<u32, VarSlot>,
    boards: HashMap<u32, BoardSlot>,
    handler: Option<Ref>,
    /// Cancel, trim, compress, conclude.
    cmp: [Option<Ref>; 4],
    /// The timer's IUIAnimationTimerClientEventHandler.
    client: Option<Ref>,
    /// References taken out of the state, released once the mutex is.
    trash: Vec<Ref>,
}

impl St {
    fn swap(&mut self, which: impl FnOnce(&mut St) -> &mut Option<Ref>, new: Option<Ref>) {
        let old = std::mem::replace(which(self), new);
        self.trash.extend(old);
    }
}

#[derive(Default)]
struct Core {
    st: Mutex<St>,
}

impl Core {
    /// Runs `f` on the state; what it put in the trash is released after the mutex.
    /// UI_E_ILLEGAL_REENTRANCY when this thread holds the state already (app code the engine
    /// runs under it, an interpolator, calling back).
    fn with<R>(&self, f: impl FnOnce(&mut St) -> R) -> Result<R, HRESULT> {
        guard::enter(self as *const Core as usize, || {
            let mut g = lock(&self.st);
            let r = f(&mut g);
            let trash = std::mem::take(&mut g.trash);
            drop(g);
            drop(trash);
            r
        })
        .ok_or(UI_E_ILLEGAL_REENTRANCY)
    }

    /// `with` for teardown that cannot fail (an object's last Release): when this thread holds
    /// the state, it runs once the thread lets it go.
    fn with_or_defer(self: &Arc<Self>, f: impl FnOnce(&mut St) + 'static) {
        if guard::holds(Arc::as_ptr(self) as usize) {
            let me = self.clone();
            guard::run_or_defer(move || {
                let _ = me.with(f);
            });
        } else {
            let _ = self.with(f);
        }
    }

    /// `with`, failing once the manager is shut down.
    fn op<R>(&self, f: impl FnOnce(&mut St) -> Result<R, HRESULT>) -> Result<R, HRESULT> {
        self.with(|st| {
            if st.eng.shutdown {
                Err(logic::UI_E_SHUTDOWN_CALLED)
            } else {
                f(st)
            }
        })?
    }
}

/// A call to an app handler, made after the state's mutex is released.
enum Call {
    Status(Ref, Ref, BoardStatus, BoardStatus),
    Updated(Ref, Ref),
    Value(Ref, Option<Ref>, Ref, f64, f64),
    Int(Ref, Option<Ref>, Ref, i32, i32),
    Manager(Option<Ref>, Option<Ref>, bool),
}

fn board_ref(st: &St, id: u32) -> Option<Ref> {
    let s = st.boards.get(&id)?;
    // SAFETY: a slot's object is alive or being destroyed (its destructor removes the slot
    // under this mutex before the memory goes).
    unsafe { try_ref::<Board>(s.obj as *mut c_void) }
}

fn var_ref(st: &St, id: u32) -> Option<Ref> {
    let s = st.vars.get(&id)?;
    // SAFETY: as board_ref.
    unsafe { try_ref::<Variable>(s.obj as *mut c_void) }
}

fn terminal(s: BoardStatus) -> bool {
    matches!(
        s,
        BoardStatus::Cancelled
            | BoardStatus::Truncated
            | BoardStatus::Finished
            | BoardStatus::InsufficientPriority
    )
}

/// The handler calls for `events`; storyboards that ended are let go (after the calls).
fn calls(st: &mut St, events: Vec<Event>) -> Vec<Call> {
    let mut out = vec![];
    for e in &events {
        match *e {
            Event::Status { board, new, old } => {
                trace!("storyboard {board}: {old:?} -> {new:?}");
                let h = st.boards.get(&board).and_then(|s| s.handler.clone());
                if let (Some(h), Some(b)) = (h, board_ref(st, board)) {
                    out.push(Call::Status(h, b, new, old));
                }
            }
            Event::Updated(board) => {
                let h = st.boards.get(&board).and_then(|s| s.handler.clone());
                if let (Some(h), Some(b)) = (h, board_ref(st, board)) {
                    out.push(Call::Updated(h, b));
                }
            }
            Event::Value {
                var,
                board,
                new,
                old,
            } => {
                let h = st.vars.get(&var).and_then(|s| s.change.clone());
                if let (Some(h), Some(v)) = (h, var_ref(st, var)) {
                    out.push(Call::Value(
                        h,
                        board.and_then(|b| board_ref(st, b)),
                        v,
                        new,
                        old,
                    ));
                }
            }
            Event::Int {
                var,
                board,
                new,
                old,
            } => {
                let h = st.vars.get(&var).and_then(|s| s.int_change.clone());
                if let (Some(h), Some(v)) = (h, var_ref(st, var)) {
                    out.push(Call::Int(
                        h,
                        board.and_then(|b| board_ref(st, b)),
                        v,
                        new,
                        old,
                    ));
                }
            }
            Event::Manager { busy } => {
                trace!("manager {}", if busy { "busy" } else { "idle" });
                out.push(Call::Manager(st.handler.clone(), st.client.clone(), busy));
            }
        }
    }
    for e in &events {
        if let Event::Status { board, new, .. } = *e
            && terminal(new)
        {
            let k = st.boards.get_mut(&board).and_then(|s| s.keep.take());
            st.trash.extend(k);
        }
    }
    out
}

fn dispatch(calls: Vec<Call>) {
    for c in calls {
        // SAFETY: (each arm) the handler Refs hold the interface their setter's parameter type
        // states; the objects passed are live for the call (held by the Call).
        let r = unsafe {
            match &c {
                Call::Status(h, b, new, old) => {
                    (h.vt::<BoardHandlerVtbl>().status)(h.0, b.0, *new as i32, *old as i32)
                }
                Call::Updated(h, b) => (h.vt::<BoardHandlerVtbl>().updated)(h.0, b.0),
                Call::Value(h, b, v, new, old) => (h.vt::<VarHandlerVtbl>().changed)(
                    h.0,
                    b.as_ref().map_or(null_mut(), |b| b.0),
                    v.0,
                    *new,
                    *old,
                ),
                Call::Int(h, b, v, new, old) => (h.vt::<VarIntHandlerVtbl>().changed)(
                    h.0,
                    b.as_ref().map_or(null_mut(), |b| b.0),
                    v.0,
                    *new,
                    *old,
                ),
                Call::Manager(h, client, busy) => {
                    let (new, old) = if *busy { (1, 0) } else { (0, 1) };
                    if let Some(c) = client {
                        (c.vt::<ManagerHandlerVtbl>().changed)(c.0, new, old);
                    }
                    match h {
                        Some(h) => (h.vt::<ManagerHandlerVtbl>().changed)(h.0, new, old),
                        None => S_OK,
                    }
                }
            }
        };
        if r < 0 {
            trace!("handler failed: {:#x}", r as u32);
        }
    }
}

// ---------------------------------------------------------------------------------------
// IUIAnimationManager (+ IUIAnimationTimerUpdateHandler)

struct Manager {
    core: Arc<Core>,
}

type F64Fn = unsafe extern "system" fn(*mut c_void, f64) -> HRESULT;
type PtrFn = unsafe extern "system" fn(*mut c_void, *mut c_void) -> HRESULT;
type OutFn = unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> HRESULT;
type F64OutFn = unsafe extern "system" fn(*mut c_void, *mut f64) -> HRESULT;
type I32OutFn = unsafe extern "system" fn(*mut c_void, *mut i32) -> HRESULT;
type TagSetFn = unsafe extern "system" fn(*mut c_void, *mut c_void, u32) -> HRESULT;
type TagGetFn = unsafe extern "system" fn(*mut c_void, *mut *mut c_void, *mut u32) -> HRESULT;
type FromTagFn =
    unsafe extern "system" fn(*mut c_void, *mut c_void, u32, *mut *mut c_void) -> HRESULT;

#[repr(C)]
struct ManagerVtbl {
    u: Unk,
    create_variable: unsafe extern "system" fn(*mut c_void, f64, *mut *mut c_void) -> HRESULT,
    schedule_transition:
        unsafe extern "system" fn(*mut c_void, *mut c_void, *mut c_void, f64) -> HRESULT,
    create_storyboard: OutFn,
    finish_all: F64Fn,
    abandon_all: VoidFn,
    update: unsafe extern "system" fn(*mut c_void, f64, *mut i32) -> HRESULT,
    variable_from_tag: FromTagFn,
    storyboard_from_tag: FromTagFn,
    get_status: I32OutFn,
    set_mode: unsafe extern "system" fn(*mut c_void, i32) -> HRESULT,
    pause: VoidFn,
    resume: VoidFn,
    set_handler: PtrFn,
    set_cancel: PtrFn,
    set_trim: PtrFn,
    set_compress: PtrFn,
    set_conclude: PtrFn,
    set_default_delay: F64Fn,
    shutdown: VoidFn,
}

#[repr(C)]
struct UpdateHandlerVtbl {
    u: Unk,
    on_update: unsafe extern "system" fn(*mut c_void, f64, *mut i32) -> HRESULT,
    set_client: PtrFn,
    clear_client: VoidFn,
}

/// The foreign view of an IUIAnimationTimerUpdateHandler (the timer calls any app's).
#[repr(C)]
struct ForeignUpdateHandlerVtbl {
    u: UnkVtbl,
    on_update: unsafe extern "system" fn(*mut c_void, f64, *mut i32) -> HRESULT,
    set_client: PtrFn,
    clear_client: VoidFn,
}

static MANAGER_VT: ManagerVtbl = ManagerVtbl {
    u: unk::<Manager, 0>(),
    create_variable: m_create_variable,
    schedule_transition: m_schedule_transition,
    create_storyboard: m_create_storyboard,
    finish_all: m_finish_all,
    abandon_all: m_abandon_all,
    update: m_update,
    variable_from_tag: m_variable_from_tag,
    storyboard_from_tag: m_storyboard_from_tag,
    get_status: m_get_status,
    set_mode: m_set_mode,
    pause: m_pause,
    resume: m_resume,
    set_handler: m_set_handler,
    set_cancel: m_set_cancel,
    set_trim: m_set_trim,
    set_compress: m_set_compress,
    set_conclude: m_set_conclude,
    set_default_delay: m_set_default_delay,
    shutdown: m_shutdown,
};

static UPDATE_VT: UpdateHandlerVtbl = UpdateHandlerVtbl {
    u: unk::<Manager, 1>(),
    on_update: u_on_update,
    set_client: u_set_client,
    clear_client: u_clear_client,
};

impl Class for Manager {
    fn vt() -> [*const c_void; 2] {
        [vt_ptr(&MANAGER_VT), vt_ptr(&UPDATE_VT)]
    }
    fn slot(iid: &GUID) -> Option<usize> {
        if *iid == IID_IUIANIMATIONMANAGER {
            Some(0)
        } else if *iid == IID_IUIANIMATIONTIMERUPDATEHANDLER {
            Some(1)
        } else {
            None
        }
    }
}

/// # Safety
/// `this` is slot 0 of a live manager.
unsafe fn core<'a>(this: *mut c_void) -> &'a Arc<Core> {
    // SAFETY: the caller's contract.
    unsafe { &data::<Manager, 0>(this).core }
}

unsafe extern "system" fn m_create_variable(
    this: *mut c_void,
    initial: f64,
    out: *mut *mut c_void,
) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }
    // SAFETY: this is slot 0 of a manager (IUIAnimationManager's vtable).
    let core = unsafe { core(this) };
    let id = match core.op(|st| Ok(st.eng.new_var(initial))) {
        Ok(id) => id,
        Err(h) => return h,
    };
    let v = new(Variable {
        core: core.clone(),
        id,
    });
    if let Err(h) = core.with(|st| {
        st.vars.insert(
            id,
            VarSlot {
                obj: v.0 as usize,
                ..VarSlot::default()
            },
        );
    }) {
        return h;
    }
    // SAFETY: out checked non-null.
    unsafe { give(out, Some(v)) }
}

/// A new storyboard of `core`.
fn create_storyboard(core: &Arc<Core>) -> Result<(Ref, u32), HRESULT> {
    let id = core.op(|st| Ok(st.eng.new_board()))?;
    let b = new(Board {
        core: core.clone(),
        id,
    });
    core.with(|st| {
        st.boards.insert(
            id,
            BoardSlot {
                obj: b.0 as usize,
                ..BoardSlot::default()
            },
        );
    })?;
    Ok((b, id))
}

unsafe extern "system" fn m_create_storyboard(this: *mut c_void, out: *mut *mut c_void) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }
    // SAFETY: this is slot 0 of a manager.
    match create_storyboard(unsafe { core(this) }) {
        // SAFETY: out checked non-null.
        Ok((b, _)) => unsafe { give(out, Some(b)) },
        Err(h) => h,
    }
}

unsafe extern "system" fn m_schedule_transition(
    this: *mut c_void,
    var: *mut c_void,
    trans: *mut c_void,
    now: f64,
) -> HRESULT {
    // SAFETY: this is slot 0 of a manager.
    let core = unsafe { core(this) };
    let (b, id) = match create_storyboard(core) {
        Ok(x) => x,
        Err(h) => return h,
    };
    // SAFETY: var and trans are the caller's interface pointers (checked in add).
    if let Err(h) = unsafe { add(&b, id, var, trans, Place::Seq) } {
        return h;
    }
    match schedule(core, &b, id, now) {
        Ok(r) => {
            trace!("ScheduleTransition: {r:?}");
            S_OK
        }
        Err(h) => h,
    }
}

unsafe extern "system" fn m_finish_all(this: *mut c_void, deadline: f64) -> HRESULT {
    // SAFETY: this is slot 0 of a manager.
    hr(unsafe { core(this) }.op(|st| st.eng.finish_all(deadline)))
}

unsafe extern "system" fn m_abandon_all(this: *mut c_void) -> HRESULT {
    // SAFETY: this is slot 0 of a manager.
    let c = unsafe { core(this) }.op(|st| {
        let ev = st.eng.abandon_all();
        Ok(calls(st, ev))
    });
    match c {
        Ok(c) => {
            dispatch(c);
            S_OK
        }
        Err(h) => h,
    }
}

fn update(core: &Core, now: f64, out: *mut i32) -> HRESULT {
    let r = core.op(|st| {
        let (changed, ev) = st.eng.update(now)?;
        Ok((changed, calls(st, ev)))
    });
    match r {
        Ok((changed, c)) => {
            dispatch(c);
            if !out.is_null() {
                // SAFETY: out is the caller's [out] UI_ANIMATION_UPDATE_RESULT, non-null.
                unsafe { *out = changed as i32 };
            }
            S_OK
        }
        Err(h) => h,
    }
}

unsafe extern "system" fn m_update(this: *mut c_void, now: f64, out: *mut i32) -> HRESULT {
    // SAFETY: this is slot 0 of a manager.
    update(unsafe { core(this) }, now, out)
}

/// The objects whose tag is (`object`, `id`).
///
/// # Safety
/// `object` is null or a live COM pointer.
unsafe fn from_tag(
    core: &Core,
    object: *mut c_void,
    id: u32,
    boards: bool,
    out: *mut *mut c_void,
) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }
    // SAFETY: the caller's contract.
    let ident = unsafe { identity(object) };
    let key = ident.as_ref().map_or(0, |r| r.0 as usize);
    let matches = |t: &Option<Tag>| {
        t.as_ref()
            .is_some_and(|(o, i)| *i == id && o.as_ref().map_or(0, |r| r.0 as usize) == key)
    };
    let r = core.op(|st| {
        let found: Vec<u32> = if boards {
            st.boards
                .iter()
                .filter(|(_, s)| matches(&s.tag))
                .map(|(k, _)| *k)
                .collect()
        } else {
            st.vars
                .iter()
                .filter(|(_, s)| matches(&s.tag))
                .map(|(k, _)| *k)
                .collect()
        };
        match found.as_slice() {
            [] => Ok(None),
            [one] => Ok(if boards {
                board_ref(st, *one)
            } else {
                var_ref(st, *one)
            }),
            _ => Err(logic::UI_E_AMBIGUOUS_MATCH),
        }
    });
    drop(ident);
    match r {
        Ok(found) => {
            let none = found.is_none();
            // SAFETY: out checked non-null.
            unsafe { give(out, found) };
            if none { S_FALSE } else { S_OK }
        }
        Err(h) => {
            // SAFETY: out checked non-null.
            unsafe { *out = null_mut() };
            h
        }
    }
}

unsafe extern "system" fn m_variable_from_tag(
    this: *mut c_void,
    object: *mut c_void,
    id: u32,
    out: *mut *mut c_void,
) -> HRESULT {
    // SAFETY: this is slot 0 of a manager; object is the caller's.
    unsafe { from_tag(core(this), object, id, false, out) }
}

unsafe extern "system" fn m_storyboard_from_tag(
    this: *mut c_void,
    object: *mut c_void,
    id: u32,
    out: *mut *mut c_void,
) -> HRESULT {
    // SAFETY: this is slot 0 of a manager; object is the caller's.
    unsafe { from_tag(core(this), object, id, true, out) }
}

unsafe extern "system" fn m_get_status(this: *mut c_void, out: *mut i32) -> HRESULT {
    // SAFETY: this is slot 0 of a manager.
    match unsafe { core(this) }.op(|st| Ok(st.eng.busy())) {
        // SAFETY: put checks out.
        Ok(b) => unsafe { put(out, b as i32) },
        Err(h) => h,
    }
}

unsafe extern "system" fn m_set_mode(this: *mut c_void, mode: i32) -> HRESULT {
    let Some(m) = logic::Mode::from_raw(mode) else {
        return E_INVALIDARG;
    };
    // SAFETY: this is slot 0 of a manager.
    hr(unsafe { core(this) }.op(|st| {
        st.eng.set_mode(m);
        Ok(())
    }))
}

unsafe extern "system" fn m_pause(this: *mut c_void) -> HRESULT {
    // SAFETY: this is slot 0 of a manager.
    hr(unsafe { core(this) }.op(|st| {
        st.eng.pause();
        Ok(())
    }))
}

unsafe extern "system" fn m_resume(this: *mut c_void) -> HRESULT {
    // SAFETY: this is slot 0 of a manager.
    hr(unsafe { core(this) }.op(|st| {
        st.eng.resume();
        Ok(())
    }))
}

/// Sets one of the manager's handler references (null clears it).
///
/// # Safety
/// `this` is slot 0 of a manager; `h` is null or a live COM pointer.
unsafe fn set_ref(
    this: *mut c_void,
    h: *mut c_void,
    which: fn(&mut St) -> &mut Option<Ref>,
) -> HRESULT {
    // SAFETY: the caller's contract.
    let r = unsafe { Ref::opt(h) };
    // SAFETY: the caller's contract.
    let res = unsafe { core(this) }.op(|st| {
        st.swap(which, r);
        Ok(())
    });
    hr(res)
}

unsafe extern "system" fn m_set_handler(this: *mut c_void, h: *mut c_void) -> HRESULT {
    // SAFETY: this is slot 0 of a manager; h is an IUIAnimationManagerEventHandler or null.
    unsafe { set_ref(this, h, |st| &mut st.handler) }
}

unsafe extern "system" fn m_set_cancel(this: *mut c_void, h: *mut c_void) -> HRESULT {
    // SAFETY: as m_set_handler (an IUIAnimationPriorityComparison).
    unsafe { set_ref(this, h, |st| &mut st.cmp[0]) }
}

unsafe extern "system" fn m_set_trim(this: *mut c_void, h: *mut c_void) -> HRESULT {
    // SAFETY: as m_set_cancel.
    unsafe { set_ref(this, h, |st| &mut st.cmp[1]) }
}

unsafe extern "system" fn m_set_compress(this: *mut c_void, h: *mut c_void) -> HRESULT {
    // SAFETY: as m_set_cancel.
    unsafe { set_ref(this, h, |st| &mut st.cmp[2]) }
}

unsafe extern "system" fn m_set_conclude(this: *mut c_void, h: *mut c_void) -> HRESULT {
    // SAFETY: as m_set_cancel.
    unsafe { set_ref(this, h, |st| &mut st.cmp[3]) }
}

unsafe extern "system" fn m_set_default_delay(this: *mut c_void, d: f64) -> HRESULT {
    if !(d.is_finite() && (d >= 0.0 || d == logic::SECONDS_EVENTUALLY)) {
        return E_INVALIDARG;
    }
    // SAFETY: this is slot 0 of a manager.
    hr(unsafe { core(this) }.op(|st| {
        st.eng.set_default_delay(d);
        Ok(())
    }))
}

unsafe extern "system" fn m_shutdown(this: *mut c_void) -> HRESULT {
    trace!("Shutdown");
    // SAFETY: this is slot 0 of a manager.
    let c = unsafe { core(this) }.op(|st| {
        let ev = st.eng.shut_down();
        let c = calls(st, ev);
        st.swap(|s| &mut s.handler, None);
        for i in 0..4 {
            st.swap(|s| &mut s.cmp[i], None);
        }
        Ok(c)
    });
    match c {
        Ok(c) => {
            dispatch(c);
            S_OK
        }
        Err(h) => h,
    }
}

unsafe extern "system" fn u_on_update(this: *mut c_void, now: f64, out: *mut i32) -> HRESULT {
    // SAFETY: this is slot 1 of a manager (IUIAnimationTimerUpdateHandler's vtable).
    update(&unsafe { data::<Manager, 1>(this) }.core, now, out)
}

unsafe extern "system" fn u_set_client(this: *mut c_void, h: *mut c_void) -> HRESULT {
    if h.is_null() {
        return E_POINTER;
    }
    // SAFETY: this is slot 1 of a manager.
    let core = &unsafe { data::<Manager, 1>(this) }.core;
    // SAFETY: h is the caller's IUIAnimationTimerClientEventHandler, non-null.
    let r = unsafe { Ref::borrowed(h) };
    let busy = core.with(|st| {
        if st.client.is_some() {
            st.trash.push(r);
            return Err(logic::UI_E_TIMER_CLIENT_ALREADY_CONNECTED);
        }
        st.client = Some(r);
        Ok(st.eng.busy())
    });
    match busy.and_then(|b| b) {
        Ok(true) => {
            // tell the new client the manager is already busy
            dispatch(vec![Call::Manager(
                None,
                // SAFETY: h is live (the caller's, and now held by the state).
                Some(unsafe { Ref::borrowed(h) }),
                true,
            )]);
            S_OK
        }
        Ok(false) => S_OK,
        Err(h) => h,
    }
}

unsafe extern "system" fn u_clear_client(this: *mut c_void) -> HRESULT {
    // SAFETY: this is slot 1 of a manager.
    let m = unsafe { data::<Manager, 1>(this) };
    hr(m.core.with(|st| st.swap(|s| &mut s.client, None)))
}

// ---------------------------------------------------------------------------------------
// IUIAnimationVariable

struct Variable {
    core: Arc<Core>,
    id: u32,
}

impl Drop for Variable {
    fn drop(&mut self) {
        let id = self.id;
        self.core.with_or_defer(move |st| {
            st.eng.remove_var(id);
            if let Some(s) = st.vars.remove(&id) {
                st.trash.extend(s.tag.and_then(|t| t.0));
                st.trash.extend(s.change);
                st.trash.extend(s.int_change);
            }
        });
    }
}

#[repr(C)]
struct VariableVtbl {
    u: Unk,
    get_value: F64OutFn,
    get_final: F64OutFn,
    get_previous: F64OutFn,
    get_int: I32OutFn,
    get_final_int: I32OutFn,
    get_previous_int: I32OutFn,
    get_storyboard: OutFn,
    set_lower: F64Fn,
    set_upper: F64Fn,
    set_rounding: unsafe extern "system" fn(*mut c_void, i32) -> HRESULT,
    set_tag: TagSetFn,
    get_tag: TagGetFn,
    set_change: PtrFn,
    set_int_change: PtrFn,
}

static VARIABLE_VT: VariableVtbl = VariableVtbl {
    u: unk::<Variable, 0>(),
    get_value: v_get_value,
    get_final: v_get_final,
    get_previous: v_get_previous,
    get_int: v_get_int,
    get_final_int: v_get_final_int,
    get_previous_int: v_get_previous_int,
    get_storyboard: v_get_storyboard,
    set_lower: v_set_lower,
    set_upper: v_set_upper,
    set_rounding: v_set_rounding,
    set_tag: v_set_tag,
    get_tag: v_get_tag,
    set_change: v_set_change,
    set_int_change: v_set_int_change,
};

impl Class for Variable {
    fn vt() -> [*const c_void; 2] {
        [vt_ptr(&VARIABLE_VT), std::ptr::null()]
    }
    fn slot(iid: &GUID) -> Option<usize> {
        (*iid == IID_IUIANIMATIONVARIABLE).then_some(0)
    }
}

/// Runs `f` on the variable `this`'s engine state.
///
/// # Safety
/// `this` is slot 0 of a live variable.
unsafe fn with_var<R>(
    this: *mut c_void,
    f: impl FnOnce(&mut St, u32) -> Result<R, HRESULT>,
) -> Result<R, HRESULT> {
    // SAFETY: the caller's contract.
    let v = unsafe { data::<Variable, 0>(this) };
    let id = v.id;
    v.core.with(|st| f(st, id))?
}

fn var_of(st: &St, id: u32) -> Result<&logic::Var, HRESULT> {
    st.eng.var(id).ok_or(E_INVALIDARG)
}

/// # Safety
/// `this` is slot 0 of a live variable; `out` null or writable.
unsafe fn var_out<T>(
    this: *mut c_void,
    out: *mut T,
    f: impl FnOnce(&St, u32) -> Result<T, HRESULT>,
) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }
    // SAFETY: the caller's contract.
    match unsafe { with_var(this, |st, id| f(st, id)) } {
        // SAFETY: out checked non-null.
        Ok(v) => unsafe { put(out, v) },
        Err(h) => h,
    }
}

unsafe extern "system" fn v_get_value(this: *mut c_void, out: *mut f64) -> HRESULT {
    // SAFETY: this is slot 0 of a variable (its vtable).
    unsafe { var_out(this, out, |st, id| Ok(var_of(st, id)?.get())) }
}

unsafe extern "system" fn v_get_final(this: *mut c_void, out: *mut f64) -> HRESULT {
    // SAFETY: as v_get_value.
    unsafe { var_out(this, out, |st, id| st.eng.final_value(id)) }
}

unsafe extern "system" fn v_get_previous(this: *mut c_void, out: *mut f64) -> HRESULT {
    // SAFETY: as v_get_value.
    unsafe { var_out(this, out, |st, id| Ok(var_of(st, id)?.get_prev())) }
}

unsafe extern "system" fn v_get_int(this: *mut c_void, out: *mut i32) -> HRESULT {
    // SAFETY: as v_get_value.
    unsafe {
        var_out(this, out, |st, id| {
            let v = var_of(st, id)?;
            Ok(logic::round(v.get(), v.rounding))
        })
    }
}

unsafe extern "system" fn v_get_final_int(this: *mut c_void, out: *mut i32) -> HRESULT {
    // SAFETY: as v_get_value.
    unsafe {
        var_out(this, out, |st, id| {
            let f = st.eng.final_value(id)?;
            Ok(logic::round(f, var_of(st, id)?.rounding))
        })
    }
}

unsafe extern "system" fn v_get_previous_int(this: *mut c_void, out: *mut i32) -> HRESULT {
    // SAFETY: as v_get_value.
    unsafe {
        var_out(this, out, |st, id| {
            let v = var_of(st, id)?;
            Ok(logic::round(v.get_prev(), v.rounding))
        })
    }
}

unsafe extern "system" fn v_get_storyboard(this: *mut c_void, out: *mut *mut c_void) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }
    // SAFETY: this is slot 0 of a variable.
    let r = unsafe {
        with_var(this, |st, id| {
            Ok(var_of(st, id)?.board.and_then(|b| board_ref(st, b)))
        })
    };
    match r {
        // SAFETY: out checked non-null.
        Ok(b) => unsafe { give(out, b) },
        Err(h) => h,
    }
}

unsafe extern "system" fn v_set_lower(this: *mut c_void, b: f64) -> HRESULT {
    if b.is_nan() {
        return E_INVALIDARG;
    }
    // SAFETY: this is slot 0 of a variable.
    hr(unsafe {
        with_var(this, |st, id| {
            let v = st.eng.var_mut(id).ok_or(E_INVALIDARG)?;
            if b > v.upper {
                return Err(E_INVALIDARG);
            }
            v.lower = b;
            Ok(())
        })
    })
}

unsafe extern "system" fn v_set_upper(this: *mut c_void, b: f64) -> HRESULT {
    if b.is_nan() {
        return E_INVALIDARG;
    }
    // SAFETY: this is slot 0 of a variable.
    hr(unsafe {
        with_var(this, |st, id| {
            let v = st.eng.var_mut(id).ok_or(E_INVALIDARG)?;
            if b < v.lower {
                return Err(E_INVALIDARG);
            }
            v.upper = b;
            Ok(())
        })
    })
}

unsafe extern "system" fn v_set_rounding(this: *mut c_void, mode: i32) -> HRESULT {
    let Some(m) = logic::Rounding::from_raw(mode) else {
        return E_INVALIDARG;
    };
    // SAFETY: this is slot 0 of a variable.
    hr(unsafe {
        with_var(this, |st, id| {
            st.eng.var_mut(id).ok_or(E_INVALIDARG)?.rounding = m;
            Ok(())
        })
    })
}

unsafe extern "system" fn v_set_tag(this: *mut c_void, object: *mut c_void, tag: u32) -> HRESULT {
    // SAFETY: object is the caller's (null or live).
    let o = unsafe { identity(object) };
    // SAFETY: this is slot 0 of a variable.
    hr(unsafe {
        with_var(this, |st, id| {
            let old = st.vars.get_mut(&id).and_then(|s| s.tag.replace((o, tag)));
            st.trash.extend(old.and_then(|t| t.0));
            Ok(())
        })
    })
}

/// # Safety
/// `object` and `id` are null or writable.
unsafe fn get_tag(
    t: Option<(Option<Ref>, u32)>,
    object: *mut *mut c_void,
    id: *mut u32,
) -> HRESULT {
    let Some((o, i)) = t else {
        return UI_E_VALUE_NOT_SET;
    };
    if !object.is_null() {
        // SAFETY: checked non-null.
        unsafe { *object = o.map_or(null_mut(), Ref::into_raw) };
    }
    if !id.is_null() {
        // SAFETY: checked non-null.
        unsafe { *id = i };
    }
    S_OK
}

unsafe extern "system" fn v_get_tag(
    this: *mut c_void,
    object: *mut *mut c_void,
    tag: *mut u32,
) -> HRESULT {
    // SAFETY: this is slot 0 of a variable.
    let t = unsafe {
        with_var(this, |st, id| {
            Ok(st
                .vars
                .get(&id)
                .and_then(|s| s.tag.as_ref().map(|(o, i)| (o.clone(), *i))))
        })
    };
    match t {
        // SAFETY: the caller's out pointers.
        Ok(t) => unsafe { get_tag(t, object, tag) },
        Err(h) => h,
    }
}

unsafe extern "system" fn v_set_change(this: *mut c_void, h: *mut c_void) -> HRESULT {
    // SAFETY: h is null or the caller's IUIAnimationVariableChangeHandler.
    let r = unsafe { Ref::opt(h) };
    // SAFETY: this is slot 0 of a variable.
    hr(unsafe {
        with_var(this, |st, id| {
            let old = match st.vars.get_mut(&id) {
                Some(s) => std::mem::replace(&mut s.change, r),
                None => r,
            };
            st.trash.extend(old);
            Ok(())
        })
    })
}

unsafe extern "system" fn v_set_int_change(this: *mut c_void, h: *mut c_void) -> HRESULT {
    // SAFETY: h is null or the caller's IUIAnimationVariableIntegerChangeHandler.
    let r = unsafe { Ref::opt(h) };
    // SAFETY: this is slot 0 of a variable.
    hr(unsafe {
        with_var(this, |st, id| {
            let old = match st.vars.get_mut(&id) {
                Some(s) => std::mem::replace(&mut s.int_change, r),
                None => r,
            };
            st.trash.extend(old);
            Ok(())
        })
    })
}

// ---------------------------------------------------------------------------------------
// IUIAnimationStoryboard

struct Board {
    core: Arc<Core>,
    id: u32,
}

impl Drop for Board {
    fn drop(&mut self) {
        let id = self.id;
        self.core.with_or_defer(move |st| {
            st.eng.remove_board(id);
            if let Some(s) = st.boards.remove(&id) {
                st.trash.extend(s.keep);
                st.trash.extend(s.tag.and_then(|t| t.0));
                st.trash.extend(s.handler);
                st.trash.extend(s.refs);
            }
        });
    }
}

type KeyOutFn = unsafe extern "system" fn(*mut c_void, isize, f64, *mut isize) -> HRESULT;

#[repr(C)]
struct BoardVtbl {
    u: Unk,
    add_transition: unsafe extern "system" fn(*mut c_void, *mut c_void, *mut c_void) -> HRESULT,
    key_at_offset: KeyOutFn,
    key_after_transition:
        unsafe extern "system" fn(*mut c_void, *mut c_void, *mut isize) -> HRESULT,
    add_at_key: unsafe extern "system" fn(*mut c_void, *mut c_void, *mut c_void, isize) -> HRESULT,
    add_between_keys:
        unsafe extern "system" fn(*mut c_void, *mut c_void, *mut c_void, isize, isize) -> HRESULT,
    repeat: unsafe extern "system" fn(*mut c_void, isize, isize, i32) -> HRESULT,
    hold: PtrFn,
    set_delay: F64Fn,
    schedule: unsafe extern "system" fn(*mut c_void, f64, *mut i32) -> HRESULT,
    conclude: VoidFn,
    finish: F64Fn,
    abandon: VoidFn,
    set_tag: TagSetFn,
    get_tag: TagGetFn,
    get_status: I32OutFn,
    elapsed: F64OutFn,
    set_handler: PtrFn,
}

static BOARD_VT: BoardVtbl = BoardVtbl {
    u: unk::<Board, 0>(),
    add_transition: b_add_transition,
    key_at_offset: b_key_at_offset,
    key_after_transition: b_key_after_transition,
    add_at_key: b_add_at_key,
    add_between_keys: b_add_between_keys,
    repeat: b_repeat,
    hold: b_hold,
    set_delay: b_set_delay,
    schedule: b_schedule,
    conclude: b_conclude,
    finish: b_finish,
    abandon: b_abandon,
    set_tag: b_set_tag,
    get_tag: b_get_tag,
    get_status: b_get_status,
    elapsed: b_elapsed,
    set_handler: b_set_handler,
};

impl Class for Board {
    fn vt() -> [*const c_void; 2] {
        [vt_ptr(&BOARD_VT), std::ptr::null()]
    }
    fn slot(iid: &GUID) -> Option<usize> {
        (*iid == IID_IUIANIMATIONSTORYBOARD).then_some(0)
    }
}

/// UI_ANIMATION_KEYFRAME_STORYBOARD_START.
const KEYFRAME_START: isize = -1;

fn key_in(k: isize) -> Option<logic::Key> {
    match k {
        KEYFRAME_START => Some(logic::KEY_START),
        k if k > 0 => Some(k as usize),
        _ => None,
    }
}

enum Place {
    Seq,
    At(logic::Key, Option<logic::Key>),
}

/// Adds the transition `trans` of `var` to the storyboard `b` (slot 0 Ref) at `place`.
///
/// # Safety
/// `var` and `trans` are null or live COM pointers.
unsafe fn add(
    b: &Ref,
    id: u32,
    var: *mut c_void,
    trans: *mut c_void,
    place: Place,
) -> Result<(), HRESULT> {
    if var.is_null() || trans.is_null() {
        return Err(E_POINTER);
    }
    if !is::<Variable>(var) || !is::<Transition>(trans) {
        return Err(E_INVALIDARG);
    }
    // SAFETY: b holds slot 0 of a storyboard.
    let core = &unsafe { data::<Board, 0>(b.0) }.core;
    // SAFETY: var is slot 0 of a variable (its vtable checked).
    let v = unsafe { data::<Variable, 0>(var) };
    if !Arc::ptr_eq(&v.core, core) {
        return Err(logic::UI_E_DIFFERENT_OWNER);
    }
    // SAFETY: trans is slot 0 of a transition (its vtable checked).
    let t = unsafe { data::<Transition, 0>(trans) };
    let nt = {
        let mut ts = lock(&t.st);
        if ts.used {
            return Err(logic::UI_E_TRANSITION_ALREADY_USED);
        }
        ts.used = true;
        NewTransition {
            var: v.id,
            tkey: trans as usize,
            def: ts.def.boxed(),
            init_value: ts.init_value,
            init_velocity: ts.init_velocity,
        }
    };
    // SAFETY: var and trans are live (the caller's).
    let keep = unsafe { [Ref::borrowed(var), Ref::borrowed(trans)] };
    let r = core.op(|st| {
        let r = match place {
            Place::Seq => st.eng.add_transition(id, nt),
            Place::At(s, e) => st.eng.add_transition_at(id, nt, s, e),
        };
        match (r.is_ok(), st.boards.get_mut(&id)) {
            (true, Some(s)) => s.refs.extend(keep),
            _ => st.trash.extend(keep),
        }
        r
    });
    if r.is_err() {
        lock(&t.st).used = false;
    }
    r
}

/// # Safety
/// `this` is slot 0 of a live storyboard.
unsafe fn board<'a>(this: *mut c_void) -> &'a Board {
    // SAFETY: the caller's contract.
    unsafe { data::<Board, 0>(this) }
}

/// # Safety
/// `this` is slot 0 of a live storyboard; `var`/`trans` null or live.
unsafe fn add_from(
    this: *mut c_void,
    var: *mut c_void,
    trans: *mut c_void,
    place: Place,
) -> HRESULT {
    // SAFETY: the caller's contract.
    let b = unsafe { Ref::borrowed(this) };
    // SAFETY: the caller's contract.
    let id = unsafe { board(this) }.id;
    // SAFETY: the caller's contract.
    hr(unsafe { add(&b, id, var, trans, place) })
}

unsafe extern "system" fn b_add_transition(
    this: *mut c_void,
    var: *mut c_void,
    trans: *mut c_void,
) -> HRESULT {
    // SAFETY: this is slot 0 of a storyboard; var/trans the caller's.
    unsafe { add_from(this, var, trans, Place::Seq) }
}

unsafe extern "system" fn b_add_at_key(
    this: *mut c_void,
    var: *mut c_void,
    trans: *mut c_void,
    key: isize,
) -> HRESULT {
    let Some(k) = key_in(key) else {
        return E_INVALIDARG;
    };
    // SAFETY: as b_add_transition.
    unsafe { add_from(this, var, trans, Place::At(k, None)) }
}

unsafe extern "system" fn b_add_between_keys(
    this: *mut c_void,
    var: *mut c_void,
    trans: *mut c_void,
    start: isize,
    end: isize,
) -> HRESULT {
    let (Some(s), Some(e)) = (key_in(start), key_in(end)) else {
        return E_INVALIDARG;
    };
    if e == logic::KEY_START {
        return E_INVALIDARG;
    }
    // SAFETY: as b_add_transition.
    unsafe { add_from(this, var, trans, Place::At(s, Some(e))) }
}

/// # Safety
/// `this` is slot 0 of a live storyboard.
unsafe fn with_board<R>(
    this: *mut c_void,
    f: impl FnOnce(&mut St, u32) -> Result<R, HRESULT>,
) -> Result<R, HRESULT> {
    // SAFETY: the caller's contract.
    let b = unsafe { board(this) };
    let id = b.id;
    b.core.op(|st| f(st, id))
}

unsafe extern "system" fn b_key_at_offset(
    this: *mut c_void,
    base: isize,
    offset: f64,
    out: *mut isize,
) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }
    let Some(k) = key_in(base) else {
        return E_INVALIDARG;
    };
    // SAFETY: this is slot 0 of a storyboard.
    match unsafe { with_board(this, |st, id| st.eng.add_key_offset(id, k, offset)) } {
        // SAFETY: out checked non-null.
        Ok(k) => unsafe { put(out, k as isize) },
        Err(h) => h,
    }
}

unsafe extern "system" fn b_key_after_transition(
    this: *mut c_void,
    trans: *mut c_void,
    out: *mut isize,
) -> HRESULT {
    if out.is_null() || trans.is_null() {
        return E_POINTER;
    }
    // SAFETY: this is slot 0 of a storyboard.
    match unsafe { with_board(this, |st, id| st.eng.add_key_after(id, trans as usize)) } {
        // SAFETY: out checked non-null.
        Ok(k) => unsafe { put(out, k as isize) },
        Err(h) => h,
    }
}

unsafe extern "system" fn b_repeat(
    this: *mut c_void,
    start: isize,
    end: isize,
    count: i32,
) -> HRESULT {
    let (Some(s), Some(e)) = (key_in(start), key_in(end)) else {
        return E_INVALIDARG;
    };
    // SAFETY: this is slot 0 of a storyboard.
    hr(unsafe { with_board(this, |st, id| st.eng.repeat(id, s, e, count)) })
}

unsafe extern "system" fn b_hold(this: *mut c_void, var: *mut c_void) -> HRESULT {
    if var.is_null() {
        return E_POINTER;
    }
    if !is::<Variable>(var) {
        return E_INVALIDARG;
    }
    // SAFETY: var is slot 0 of a variable (its vtable checked).
    let v = unsafe { data::<Variable, 0>(var) };
    // SAFETY: this is slot 0 of a storyboard.
    if !Arc::ptr_eq(&v.core, &unsafe { board(this) }.core) {
        return logic::UI_E_DIFFERENT_OWNER;
    }
    let vid = v.id;
    // SAFETY: var is live (the caller's).
    let keep = unsafe { Ref::borrowed(var) };
    // SAFETY: this is slot 0 of a storyboard.
    hr(unsafe {
        with_board(this, |st, id| {
            st.eng.hold(id, vid)?;
            if let Some(s) = st.boards.get_mut(&id) {
                s.refs.push(keep);
            }
            Ok(())
        })
    })
}

unsafe extern "system" fn b_set_delay(this: *mut c_void, d: f64) -> HRESULT {
    // SAFETY: this is slot 0 of a storyboard.
    hr(unsafe { with_board(this, |st, id| st.eng.set_delay(id, d)) })
}

/// Asks `cmp` whether `new` has priority over `scheduled`.
fn has_priority(cmp: &Ref, scheduled: &Ref, new: &Ref, effect: logic::Effect) -> bool {
    // SAFETY: cmp is an IUIAnimationPriorityComparison (its setter's type); the storyboards
    // are live (held).
    let r = unsafe {
        (cmp.vt::<ComparisonVtbl>().has_priority)(cmp.0, scheduled.0, new.0, effect as i32)
    };
    r == S_OK
}

/// Schedules the storyboard `b` (slot 0 Ref, id `id`) at `now`.
fn schedule(core: &Arc<Core>, b: &Ref, id: u32, now: f64) -> Result<logic::SchedResult, HRESULT> {
    if !now.is_finite() {
        return Err(E_INVALIDARG);
    }
    let (conflicts, cmp) = core.op(|st| {
        let mut v = vec![];
        for c in st.eng.conflicts(id, now) {
            if let Some(r) = board_ref(st, c.board) {
                v.push((c, r));
            }
        }
        Ok((v, st.cmp.clone()))
    })?;
    let mut decisions = vec![];
    for (c, other) in &conflicts {
        let ask = |i: usize| {
            cmp[i]
                .as_ref()
                .is_some_and(|x| has_priority(x, other, b, c.effect))
        };
        let d = if !c.started && ask(0) {
            Decision::Cancel
        } else if ask(1) {
            Decision::Trim
        } else if ask(3) {
            Decision::Conclude
        } else if ask(2) {
            Decision::Compress
        } else {
            Decision::None
        };
        decisions.push((c.board, d));
    }
    drop(conflicts);
    drop(cmp);
    let r = core.op(|st| {
        let (res, ev) = st.eng.schedule(id, now, &decisions)?;
        if st
            .eng
            .board(id)
            .is_some_and(|x| x.status == BoardStatus::Scheduled)
            && let Some(s) = st.boards.get_mut(&id)
            && s.keep.is_none()
        {
            s.keep = Some(b.clone());
        }
        Ok((res, calls(st, ev)))
    });
    match r {
        Ok((res, c)) => {
            trace!("storyboard {id}: Schedule({now:.3}) {res:?}, decisions {decisions:?}");
            dispatch(c);
            Ok(res)
        }
        Err(h) => {
            trace!("storyboard {id}: Schedule({now:.3}) failed {:#x}", h as u32);
            Err(h)
        }
    }
}

unsafe extern "system" fn b_schedule(this: *mut c_void, now: f64, out: *mut i32) -> HRESULT {
    // SAFETY: this is slot 0 of a storyboard.
    let bd = unsafe { board(this) };
    // SAFETY: as above.
    let me = unsafe { Ref::borrowed(this) };
    let r = schedule(&bd.core, &me, bd.id, now);
    drop(me);
    match r {
        Ok(res) => {
            if !out.is_null() {
                // SAFETY: out is the caller's [out] result, non-null.
                unsafe { *out = res as i32 };
            }
            S_OK
        }
        Err(h) => h,
    }
}

unsafe extern "system" fn b_conclude(this: *mut c_void) -> HRESULT {
    // SAFETY: this is slot 0 of a storyboard.
    hr(unsafe { with_board(this, |st, id| st.eng.conclude(id)) })
}

unsafe extern "system" fn b_finish(this: *mut c_void, deadline: f64) -> HRESULT {
    // SAFETY: this is slot 0 of a storyboard.
    hr(unsafe { with_board(this, |st, id| st.eng.finish(id, deadline)) })
}

unsafe extern "system" fn b_abandon(this: *mut c_void) -> HRESULT {
    // SAFETY: this is slot 0 of a storyboard.
    let c = unsafe {
        with_board(this, |st, id| {
            let ev = st.eng.abandon(id);
            Ok(calls(st, ev))
        })
    };
    match c {
        Ok(c) => {
            dispatch(c);
            S_OK
        }
        Err(h) => h,
    }
}

unsafe extern "system" fn b_set_tag(this: *mut c_void, object: *mut c_void, tag: u32) -> HRESULT {
    // SAFETY: object is null or the caller's live object.
    let o = unsafe { identity(object) };
    // SAFETY: this is slot 0 of a storyboard.
    let b = unsafe { board(this) };
    let id = b.id;
    hr(b.core.with(|st| {
        let old = st.boards.get_mut(&id).and_then(|s| s.tag.replace((o, tag)));
        st.trash.extend(old.and_then(|t| t.0));
    }))
}

unsafe extern "system" fn b_get_tag(
    this: *mut c_void,
    object: *mut *mut c_void,
    tag: *mut u32,
) -> HRESULT {
    // SAFETY: this is slot 0 of a storyboard.
    let b = unsafe { board(this) };
    let id = b.id;
    let t = match b.core.with(|st| {
        st.boards
            .get(&id)
            .and_then(|s| s.tag.as_ref().map(|(o, i)| (o.clone(), *i)))
    }) {
        Ok(t) => t,
        Err(h) => return h,
    };
    // SAFETY: the caller's out pointers.
    unsafe { get_tag(t, object, tag) }
}

unsafe extern "system" fn b_get_status(this: *mut c_void, out: *mut i32) -> HRESULT {
    // SAFETY: this is slot 0 of a storyboard.
    let b = unsafe { board(this) };
    let id = b.id;
    let s = match b.core.with(|st| st.eng.board(id).map(|x| x.status)) {
        Ok(s) => s,
        Err(h) => return h,
    };
    match s {
        // SAFETY: put checks out.
        Some(s) => unsafe { put(out, s as i32) },
        None => E_INVALIDARG,
    }
}

unsafe extern "system" fn b_elapsed(this: *mut c_void, out: *mut f64) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }
    // SAFETY: this is slot 0 of a storyboard.
    match unsafe { with_board(this, |st, id| st.eng.elapsed(id)) } {
        // SAFETY: out checked non-null.
        Ok(t) => unsafe { put(out, t) },
        Err(h) => h,
    }
}

unsafe extern "system" fn b_set_handler(this: *mut c_void, h: *mut c_void) -> HRESULT {
    // SAFETY: h is null or the caller's IUIAnimationStoryboardEventHandler.
    let r = unsafe { Ref::opt(h) };
    // SAFETY: this is slot 0 of a storyboard.
    let b = unsafe { board(this) };
    let id = b.id;
    hr(b.core.with(|st| {
        let old = match st.boards.get_mut(&id) {
            Some(s) => std::mem::replace(&mut s.handler, r),
            None => r,
        };
        st.trash.extend(old);
    }))
}

// ---------------------------------------------------------------------------------------
// IUIAnimationTransition

enum TDef {
    Lib(Spec),
    Custom(Ref),
}

impl TDef {
    fn boxed(&self) -> Box<dyn Def> {
        match self {
            TDef::Lib(s) => Box::new(*s),
            TDef::Custom(i) => Box::new(Custom { i: i.clone() }),
        }
    }
}

struct TState {
    def: TDef,
    init_value: Option<f64>,
    init_velocity: Option<f64>,
    used: bool,
}

struct Transition {
    st: Mutex<TState>,
}

#[repr(C)]
struct TransitionVtbl {
    u: Unk,
    set_initial_value: F64Fn,
    set_initial_velocity: F64Fn,
    is_duration_known: VoidFn,
    get_duration: F64OutFn,
}

static TRANSITION_VT: TransitionVtbl = TransitionVtbl {
    u: unk::<Transition, 0>(),
    set_initial_value: t_set_initial_value,
    set_initial_velocity: t_set_initial_velocity,
    is_duration_known: t_is_duration_known,
    get_duration: t_get_duration,
};

impl Class for Transition {
    fn vt() -> [*const c_void; 2] {
        [vt_ptr(&TRANSITION_VT), std::ptr::null()]
    }
    fn slot(iid: &GUID) -> Option<usize> {
        (*iid == IID_IUIANIMATIONTRANSITION).then_some(0)
    }
}

fn new_transition(def: TDef) -> Ref {
    new(Transition {
        st: Mutex::new(TState {
            def,
            init_value: None,
            init_velocity: None,
            used: false,
        }),
    })
}

unsafe extern "system" fn t_set_initial_value(this: *mut c_void, v: f64) -> HRESULT {
    if !v.is_finite() {
        return E_INVALIDARG;
    }
    // SAFETY: this is slot 0 of a transition.
    let mut s = lock(&unsafe { data::<Transition, 0>(this) }.st);
    if s.used {
        return UI_E_OBJECT_SEALED;
    }
    s.init_value = Some(v);
    S_OK
}

unsafe extern "system" fn t_set_initial_velocity(this: *mut c_void, v: f64) -> HRESULT {
    if !v.is_finite() {
        return E_INVALIDARG;
    }
    // SAFETY: this is slot 0 of a transition.
    let mut s = lock(&unsafe { data::<Transition, 0>(this) }.st);
    if s.used {
        return UI_E_OBJECT_SEALED;
    }
    s.init_velocity = Some(v);
    S_OK
}

/// The duration a transition knows before it starts.
///
/// # Safety
/// `this` is slot 0 of a live transition.
unsafe fn known_duration(this: *mut c_void) -> Option<f64> {
    // SAFETY: the caller's contract.
    let def = lock(&unsafe { data::<Transition, 0>(this) }.st).def.boxed();
    def.known_duration()
}

unsafe extern "system" fn t_is_duration_known(this: *mut c_void) -> HRESULT {
    // SAFETY: this is slot 0 of a transition.
    if unsafe { known_duration(this) }.is_some() {
        S_OK
    } else {
        S_FALSE
    }
}

unsafe extern "system" fn t_get_duration(this: *mut c_void, out: *mut f64) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }
    // SAFETY: this is slot 0 of a transition.
    match unsafe { known_duration(this) } {
        // SAFETY: out checked non-null.
        Some(d) => unsafe { put(out, d) },
        None => logic::UI_E_VALUE_NOT_DETERMINED,
    }
}

/// A transition over an app's IUIAnimationInterpolator.
struct Custom {
    i: Ref,
}

impl Custom {
    fn vt(&self) -> &InterpolatorVtbl {
        // SAFETY: i is an IUIAnimationInterpolator (CreateTransition's argument type).
        unsafe { self.i.vt::<InterpolatorVtbl>() }
    }

    fn f64_of(
        &self,
        f: unsafe extern "system" fn(*mut c_void, *mut f64) -> HRESULT,
    ) -> Option<f64> {
        let mut v = 0.0;
        // SAFETY: f is one of the interpolator's getters; v is writable.
        (unsafe { f(self.i.0, &mut v) } >= 0 && v.is_finite()).then_some(v)
    }
}

impl Def for Custom {
    fn known_duration(&self) -> Option<f64> {
        let (mut a, mut b, mut c) = (0, 0, 0);
        // SAFETY: the interpolator's GetDependencies; the out pointers are writable.
        let r = unsafe { (self.vt().dependencies)(self.i.0, &mut a, &mut b, &mut c) };
        if r < 0 || c != 0 {
            return None;
        }
        self.f64_of(self.vt().get_duration)
    }

    fn bind(&self, v0: f64, vel0: f64, duration: Option<f64>) -> Box<dyn logic::Curve> {
        // SAFETY: the interpolator's setters.
        unsafe {
            (self.vt().set_initial)(self.i.0, v0, vel0);
            if let Some(d) = duration {
                (self.vt().set_duration)(self.i.0, d);
            }
        }
        let d = self
            .f64_of(self.vt().get_duration)
            .filter(|d| *d >= 0.0)
            .unwrap_or(0.0);
        let mut c = CustomCurve {
            i: self.i.clone(),
            d,
            fin: v0,
        };
        let fin = match self.f64_of(self.vt().get_final) {
            Some(f) => f,
            None => c.interp(self.vt().value, d).unwrap_or(v0),
        };
        c.fin = fin;
        Box::new(c)
    }
}

struct CustomCurve {
    i: Ref,
    d: f64,
    fin: f64,
}

impl CustomCurve {
    fn interp(
        &self,
        f: unsafe extern "system" fn(*mut c_void, f64, *mut f64) -> HRESULT,
        t: f64,
    ) -> Option<f64> {
        let mut v = 0.0;
        // SAFETY: f is the interpolator's InterpolateValue/Velocity; v is writable.
        (unsafe { f(self.i.0, t, &mut v) } >= 0 && v.is_finite()).then_some(v)
    }

    fn vt(&self) -> &InterpolatorVtbl {
        // SAFETY: i is an IUIAnimationInterpolator.
        unsafe { self.i.vt::<InterpolatorVtbl>() }
    }
}

impl logic::Curve for CustomCurve {
    fn duration(&self) -> f64 {
        self.d
    }
    fn value(&self, t: f64) -> f64 {
        if t >= self.d {
            return self.fin;
        }
        self.interp(self.vt().value, t.max(0.0)).unwrap_or(self.fin)
    }
    fn velocity(&self, t: f64) -> f64 {
        self.interp(self.vt().velocity, t.clamp(0.0, self.d))
            .unwrap_or(0.0)
    }
    fn final_value(&self) -> f64 {
        self.fin
    }
}

// ---------------------------------------------------------------------------------------
// IUIAnimationTransitionLibrary, IUIAnimationTransitionFactory

struct Library;

type TOut = *mut *mut c_void;

#[repr(C)]
struct LibraryVtbl {
    u: Unk,
    instantaneous: unsafe extern "system" fn(*mut c_void, f64, TOut) -> HRESULT,
    constant: unsafe extern "system" fn(*mut c_void, f64, TOut) -> HRESULT,
    discrete: unsafe extern "system" fn(*mut c_void, f64, f64, f64, TOut) -> HRESULT,
    linear: unsafe extern "system" fn(*mut c_void, f64, f64, TOut) -> HRESULT,
    linear_from_speed: unsafe extern "system" fn(*mut c_void, f64, f64, TOut) -> HRESULT,
    sinusoidal_from_velocity: unsafe extern "system" fn(*mut c_void, f64, f64, TOut) -> HRESULT,
    sinusoidal_from_range:
        unsafe extern "system" fn(*mut c_void, f64, f64, f64, f64, i32, TOut) -> HRESULT,
    accelerate_decelerate:
        unsafe extern "system" fn(*mut c_void, f64, f64, f64, f64, TOut) -> HRESULT,
    reversal: unsafe extern "system" fn(*mut c_void, f64, TOut) -> HRESULT,
    cubic: unsafe extern "system" fn(*mut c_void, f64, f64, f64, TOut) -> HRESULT,
    smooth_stop: unsafe extern "system" fn(*mut c_void, f64, f64, TOut) -> HRESULT,
    parabolic: unsafe extern "system" fn(*mut c_void, f64, f64, f64, TOut) -> HRESULT,
}

static LIBRARY_VT: LibraryVtbl = LibraryVtbl {
    u: unk::<Library, 0>(),
    instantaneous: l_instantaneous,
    constant: l_constant,
    discrete: l_discrete,
    linear: l_linear,
    linear_from_speed: l_linear_from_speed,
    sinusoidal_from_velocity: l_sinusoidal_from_velocity,
    sinusoidal_from_range: l_sinusoidal_from_range,
    accelerate_decelerate: l_accelerate_decelerate,
    reversal: l_reversal,
    cubic: l_cubic,
    smooth_stop: l_smooth_stop,
    parabolic: l_parabolic,
};

impl Class for Library {
    fn vt() -> [*const c_void; 2] {
        [vt_ptr(&LIBRARY_VT), std::ptr::null()]
    }
    fn slot(iid: &GUID) -> Option<usize> {
        (*iid == IID_IUIANIMATIONTRANSITIONLIBRARY).then_some(0)
    }
}

/// A library transition into `*out`.
///
/// # Safety
/// `out` is null or writable.
unsafe fn library(spec: Spec, out: TOut) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }
    if !spec.valid() {
        trace!("{spec:?}: invalid");
        // SAFETY: out checked non-null.
        unsafe { *out = null_mut() };
        return E_INVALIDARG;
    }
    trace!("{spec:?}");
    // SAFETY: out checked non-null.
    unsafe { give(out, Some(new_transition(TDef::Lib(spec)))) }
}

unsafe extern "system" fn l_instantaneous(_: *mut c_void, to: f64, out: TOut) -> HRESULT {
    // SAFETY: out is the caller's.
    unsafe { library(Spec::Instantaneous { to }, out) }
}

unsafe extern "system" fn l_constant(_: *mut c_void, d: f64, out: TOut) -> HRESULT {
    // SAFETY: out is the caller's.
    unsafe { library(Spec::Constant { d }, out) }
}

unsafe extern "system" fn l_discrete(
    _: *mut c_void,
    delay: f64,
    to: f64,
    hold: f64,
    out: TOut,
) -> HRESULT {
    // SAFETY: out is the caller's.
    unsafe { library(Spec::Discrete { delay, to, hold }, out) }
}

unsafe extern "system" fn l_linear(_: *mut c_void, d: f64, to: f64, out: TOut) -> HRESULT {
    // SAFETY: out is the caller's.
    unsafe { library(Spec::Linear { d, to }, out) }
}

unsafe extern "system" fn l_linear_from_speed(
    _: *mut c_void,
    speed: f64,
    to: f64,
    out: TOut,
) -> HRESULT {
    // SAFETY: out is the caller's.
    unsafe { library(Spec::LinearFromSpeed { speed, to }, out) }
}

unsafe extern "system" fn l_sinusoidal_from_velocity(
    _: *mut c_void,
    d: f64,
    period: f64,
    out: TOut,
) -> HRESULT {
    // SAFETY: out is the caller's.
    unsafe { library(Spec::SinusoidalFromVelocity { d, period }, out) }
}

unsafe extern "system" fn l_sinusoidal_from_range(
    _: *mut c_void,
    d: f64,
    min: f64,
    max: f64,
    period: f64,
    slope: i32,
    out: TOut,
) -> HRESULT {
    let decreasing = match slope {
        0 => false,
        1 => true,
        _ => return E_INVALIDARG,
    };
    // SAFETY: out is the caller's.
    unsafe {
        library(
            Spec::SinusoidalFromRange {
                d,
                min,
                max,
                period,
                decreasing,
            },
            out,
        )
    }
}

unsafe extern "system" fn l_accelerate_decelerate(
    _: *mut c_void,
    d: f64,
    to: f64,
    accel: f64,
    decel: f64,
    out: TOut,
) -> HRESULT {
    // SAFETY: out is the caller's.
    unsafe {
        library(
            Spec::AccelerateDecelerate {
                d,
                to,
                accel,
                decel,
            },
            out,
        )
    }
}

unsafe extern "system" fn l_reversal(_: *mut c_void, d: f64, out: TOut) -> HRESULT {
    // SAFETY: out is the caller's.
    unsafe { library(Spec::Reversal { d }, out) }
}

unsafe extern "system" fn l_cubic(_: *mut c_void, d: f64, to: f64, vel: f64, out: TOut) -> HRESULT {
    // SAFETY: out is the caller's.
    unsafe { library(Spec::Cubic { d, to, vel }, out) }
}

unsafe extern "system" fn l_smooth_stop(_: *mut c_void, max_d: f64, to: f64, out: TOut) -> HRESULT {
    // SAFETY: out is the caller's.
    unsafe { library(Spec::SmoothStop { max_d, to }, out) }
}

unsafe extern "system" fn l_parabolic(
    _: *mut c_void,
    to: f64,
    vel: f64,
    accel: f64,
    out: TOut,
) -> HRESULT {
    // SAFETY: out is the caller's.
    unsafe { library(Spec::Parabolic { to, vel, accel }, out) }
}

struct Factory;

#[repr(C)]
struct FactoryVtbl {
    u: Unk,
    create: unsafe extern "system" fn(*mut c_void, *mut c_void, TOut) -> HRESULT,
}

static FACTORY_VT: FactoryVtbl = FactoryVtbl {
    u: unk::<Factory, 0>(),
    create: f_create,
};

impl Class for Factory {
    fn vt() -> [*const c_void; 2] {
        [vt_ptr(&FACTORY_VT), std::ptr::null()]
    }
    fn slot(iid: &GUID) -> Option<usize> {
        (*iid == IID_IUIANIMATIONTRANSITIONFACTORY).then_some(0)
    }
}

unsafe extern "system" fn f_create(_: *mut c_void, interp: *mut c_void, out: TOut) -> HRESULT {
    if out.is_null() || interp.is_null() {
        return E_POINTER;
    }
    trace!("custom transition");
    // SAFETY: interp is the caller's IUIAnimationInterpolator, non-null.
    let i = unsafe { Ref::borrowed(interp) };
    // SAFETY: out checked non-null.
    unsafe { give(out, Some(new_transition(TDef::Custom(i)))) }
}

// ---------------------------------------------------------------------------------------
// IUIAnimationTimer

const IDLE_CONTINUE: i32 = 0;
const IDLE_DISABLE: i32 = 1;

struct TState2 {
    handler: Option<Ref>,
    idle: i32,
    events: Option<Ref>,
    enabled: bool,
    busy: bool,
    dead: bool,
    thread: bool,
    fps: u32,
}

struct TimerCore {
    st: Mutex<TState2>,
    cv: Condvar,
}

impl TimerCore {
    fn ticking(s: &TState2) -> bool {
        s.enabled && s.handler.is_some() && (s.busy || s.idle == IDLE_CONTINUE)
    }
}

struct Timer {
    core: Arc<TimerCore>,
}

impl Drop for Timer {
    fn drop(&mut self) {
        let (h, ev) = {
            let mut s = lock(&self.core.st);
            s.dead = true;
            (s.handler.take(), s.events.take())
        };
        self.core.cv.notify_all();
        if let Some(h) = &h {
            // SAFETY: h is an IUIAnimationTimerUpdateHandler (its setter's type).
            unsafe { (h.vt::<ForeignUpdateHandlerVtbl>().clear_client)(h.0) };
        }
        drop((h, ev));
    }
}

#[repr(C)]
struct TimerVtbl {
    u: Unk,
    set_update_handler: unsafe extern "system" fn(*mut c_void, *mut c_void, i32) -> HRESULT,
    set_event_handler: PtrFn,
    enable: VoidFn,
    disable: VoidFn,
    is_enabled: VoidFn,
    get_time: F64OutFn,
    set_fps_threshold: unsafe extern "system" fn(*mut c_void, u32) -> HRESULT,
}

static TIMER_VT: TimerVtbl = TimerVtbl {
    u: unk::<Timer, 0>(),
    set_update_handler: tm_set_update_handler,
    set_event_handler: tm_set_event_handler,
    enable: tm_enable,
    disable: tm_disable,
    is_enabled: tm_is_enabled,
    get_time: tm_get_time,
    set_fps_threshold: tm_set_fps_threshold,
};

impl Class for Timer {
    fn vt() -> [*const c_void; 2] {
        [vt_ptr(&TIMER_VT), std::ptr::null()]
    }
    fn slot(iid: &GUID) -> Option<usize> {
        (*iid == IID_IUIANIMATIONTIMER).then_some(0)
    }
}

/// The timer's IUIAnimationTimerClientEventHandler, handed to its update handler.
struct Client {
    core: Weak<TimerCore>,
}

#[repr(C)]
struct ClientVtbl {
    u: Unk,
    changed: unsafe extern "system" fn(*mut c_void, i32, i32) -> HRESULT,
}

static CLIENT_VT: ClientVtbl = ClientVtbl {
    u: unk::<Client, 0>(),
    changed: c_changed,
};

impl Class for Client {
    fn vt() -> [*const c_void; 2] {
        [vt_ptr(&CLIENT_VT), std::ptr::null()]
    }
    fn slot(iid: &GUID) -> Option<usize> {
        (*iid == IID_IUIANIMATIONTIMERCLIENTEVENTHANDLER).then_some(0)
    }
}

unsafe extern "system" fn c_changed(this: *mut c_void, new: i32, _old: i32) -> HRESULT {
    // SAFETY: this is slot 0 of a client.
    if let Some(core) = unsafe { data::<Client, 0>(this) }.core.upgrade() {
        lock(&core.st).busy = new == 1;
        core.cv.notify_all();
    }
    S_OK
}

/// # Safety
/// `this` is slot 0 of a live timer.
unsafe fn timer<'a>(this: *mut c_void) -> &'a Arc<TimerCore> {
    // SAFETY: the caller's contract.
    unsafe { &data::<Timer, 0>(this).core }
}

unsafe extern "system" fn tm_set_update_handler(
    this: *mut c_void,
    h: *mut c_void,
    idle: i32,
) -> HRESULT {
    if idle != IDLE_CONTINUE && idle != IDLE_DISABLE {
        return E_INVALIDARG;
    }
    // SAFETY: this is slot 0 of a timer.
    let core = unsafe { timer(this) };
    // the old handler first lets go of this timer (so the same handler can be set again)
    let old = {
        let mut s = lock(&core.st);
        s.busy = false;
        s.handler.take()
    };
    if let Some(o) = &old {
        // SAFETY: o is an IUIAnimationTimerUpdateHandler (set here before).
        unsafe { (o.vt::<ForeignUpdateHandlerVtbl>().clear_client)(o.0) };
    }
    drop(old);
    // SAFETY: h is null or the caller's IUIAnimationTimerUpdateHandler.
    let new_h = unsafe { Ref::opt(h) };
    if let Some(n) = &new_h {
        let client = new(Client {
            core: Arc::downgrade(core),
        });
        // SAFETY: n is an IUIAnimationTimerUpdateHandler; client is live. A busy manager
        // reports it to the client right away.
        let r = unsafe { (n.vt::<ForeignUpdateHandlerVtbl>().set_client)(n.0, client.0) };
        if r < 0 {
            return r;
        }
    }
    {
        let mut s = lock(&core.st);
        s.idle = idle;
        s.handler = new_h;
    }
    core.cv.notify_all();
    S_OK
}

unsafe extern "system" fn tm_set_event_handler(this: *mut c_void, h: *mut c_void) -> HRESULT {
    // SAFETY: this is slot 0 of a timer.
    let core = unsafe { timer(this) };
    // SAFETY: h is null or the caller's IUIAnimationTimerEventHandler.
    let r = unsafe { Ref::opt(h) };
    let old = std::mem::replace(&mut lock(&core.st).events, r);
    drop(old);
    S_OK
}

unsafe extern "system" fn tm_enable(this: *mut c_void) -> HRESULT {
    // SAFETY: this is slot 0 of a timer.
    let core = unsafe { timer(this) };
    let spawn = {
        let mut s = lock(&core.st);
        s.enabled = true;
        !std::mem::replace(&mut s.thread, true)
    };
    if spawn {
        let c = core.clone();
        if std::thread::Builder::new()
            .name("vmmate uianimation timer".into())
            .spawn(move || frames(c))
            .is_err()
        {
            lock(&core.st).thread = false;
            return E_INVALIDARG;
        }
    }
    core.cv.notify_all();
    trace!("timer enabled");
    S_OK
}

unsafe extern "system" fn tm_disable(this: *mut c_void) -> HRESULT {
    // SAFETY: this is slot 0 of a timer.
    lock(&unsafe { timer(this) }.st).enabled = false;
    S_OK
}

unsafe extern "system" fn tm_is_enabled(this: *mut c_void) -> HRESULT {
    // SAFETY: this is slot 0 of a timer.
    if lock(&unsafe { timer(this) }.st).enabled {
        S_OK
    } else {
        S_FALSE
    }
}

unsafe extern "system" fn tm_get_time(_: *mut c_void, out: *mut f64) -> HRESULT {
    // SAFETY: put checks out.
    unsafe { put(out, seconds()) }
}

unsafe extern "system" fn tm_set_fps_threshold(this: *mut c_void, fps: u32) -> HRESULT {
    // SAFETY: this is slot 0 of a timer.
    lock(&unsafe { timer(this) }.st).fps = fps;
    S_OK
}

/// The frame thread: while the timer ticks, about every 16.7 ms OnPreUpdate, the update
/// handler's OnUpdate(now), OnPostUpdate; OnRenderingTooSlow when a second's frames fall below
/// the threshold.
fn frames(core: Arc<TimerCore>) {
    use std::time::{Duration, Instant};
    com_init_mta();
    let period = Duration::from_micros(16_667);
    let mut next = Instant::now();
    let mut window = (Instant::now(), 0u32);
    loop {
        let (h, ev, fps) = {
            let mut s = lock(&core.st);
            let mut waited = false;
            while !s.dead && !TimerCore::ticking(&s) {
                waited = true;
                s = core.cv.wait(s).unwrap_or_else(|e| e.into_inner());
            }
            if s.dead {
                s.thread = false;
                return;
            }
            if waited {
                next = Instant::now();
                window = (next, 0);
            }
            (s.handler.clone(), s.events.clone(), s.fps)
        };
        let Some(h) = h else { continue };
        // SAFETY: (the calls) h is an IUIAnimationTimerUpdateHandler and ev an
        // IUIAnimationTimerEventHandler (their setters' types), held for the calls.
        unsafe {
            if let Some(e) = &ev {
                (e.vt::<TimerEventsVtbl>().pre)(e.0);
            }
            let mut r = 0;
            (h.vt::<ForeignUpdateHandlerVtbl>().on_update)(h.0, seconds(), &mut r);
            if let Some(e) = &ev {
                (e.vt::<TimerEventsVtbl>().post)(e.0);
            }
        }
        window.1 += 1;
        let span = window.0.elapsed();
        if span >= Duration::from_secs(1) {
            let rate = (window.1 as f64 / span.as_secs_f64()) as u32;
            if fps > 0
                && rate < fps
                && let Some(e) = &ev
            {
                // SAFETY: as above.
                unsafe { (e.vt::<TimerEventsVtbl>().too_slow)(e.0, rate) };
            }
            window = (Instant::now(), 0);
        }
        drop((h, ev));
        next += period;
        let now = Instant::now();
        if next > now {
            std::thread::sleep(next - now);
        } else {
            next = now;
        }
    }
}

// ---------------------------------------------------------------------------------------
// Class factories and exports

#[derive(Clone, Copy, Debug)]
enum Kind {
    Manager,
    Timer,
    Library,
    Factory,
}

struct ClassFactory {
    kind: Kind,
}

#[repr(C)]
struct ClassFactoryVtbl {
    u: Unk,
    create: unsafe extern "system" fn(
        *mut c_void,
        *mut c_void,
        *const GUID,
        *mut *mut c_void,
    ) -> HRESULT,
    lock_server: unsafe extern "system" fn(*mut c_void, i32) -> HRESULT,
}

static CLASS_FACTORY_VT: ClassFactoryVtbl = ClassFactoryVtbl {
    u: unk::<ClassFactory, 0>(),
    create: cf_create,
    lock_server: cf_lock_server,
};

impl Class for ClassFactory {
    fn vt() -> [*const c_void; 2] {
        [vt_ptr(&CLASS_FACTORY_VT), std::ptr::null()]
    }
    fn slot(iid: &GUID) -> Option<usize> {
        (*iid == IID_ICLASSFACTORY).then_some(0)
    }
}

/// QueryInterface on `r` for `iid` into `out` (then `r` is released).
///
/// # Safety
/// `iid` and `out` are the caller's (checked non-null).
unsafe fn query(r: Ref, iid: *const GUID, out: *mut *mut c_void) -> HRESULT {
    // SAFETY: r is live; iid/out the caller's.
    unsafe { ((**(r.0 as *mut *const UnkVtbl)).qi)(r.0, iid, out) }
}

unsafe extern "system" fn cf_create(
    this: *mut c_void,
    outer: *mut c_void,
    iid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    if out.is_null() || iid.is_null() {
        return E_POINTER;
    }
    // SAFETY: out checked non-null.
    unsafe { *out = null_mut() };
    if !outer.is_null() {
        return CLASS_E_NOAGGREGATION;
    }
    // SAFETY: this is slot 0 of a class factory.
    let kind = unsafe { data::<ClassFactory, 0>(this) }.kind;
    let r = match kind {
        Kind::Manager => new(Manager {
            core: Arc::new(Core::default()),
        }),
        Kind::Timer => new(Timer {
            core: Arc::new(TimerCore {
                st: Mutex::new(TState2 {
                    handler: None,
                    idle: IDLE_CONTINUE,
                    events: None,
                    enabled: false,
                    busy: false,
                    dead: false,
                    thread: false,
                    fps: 0,
                }),
                cv: Condvar::new(),
            }),
        }),
        Kind::Library => new(Library),
        Kind::Factory => new(Factory),
    };
    // SAFETY: iid checked non-null.
    trace!("CreateInstance {kind:?} as {}", unsafe { *iid });
    // SAFETY: iid/out the caller's, checked.
    unsafe { query(r, iid, out) }
}

unsafe extern "system" fn cf_lock_server(_: *mut c_void, _: i32) -> HRESULT {
    S_OK
}

type GetClassObject =
    unsafe extern "system" fn(*const GUID, *const GUID, *mut *mut c_void) -> HRESULT;

/// # Safety
/// `clsid` and `iid` are null or valid GUIDs; `out` is null or writable.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn DllGetClassObject(
    clsid: *const GUID,
    iid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    if clsid.is_null() || iid.is_null() || out.is_null() {
        return E_POINTER;
    }
    // SAFETY: checked non-null.
    let c = unsafe { *clsid };
    let kind = if c == CLSID_UIANIMATIONMANAGER {
        Kind::Manager
    } else if c == CLSID_UIANIMATIONTIMER {
        Kind::Timer
    } else if c == CLSID_UIANIMATIONTRANSITIONLIBRARY {
        Kind::Library
    } else if c == CLSID_UIANIMATIONTRANSITIONFACTORY {
        Kind::Factory
    } else {
        trace!("DllGetClassObject({c}): Wine's");
        // SAFETY: Wine's DllGetClassObject has this signature.
        return match unsafe { proc::<GetClassObject>("uianimation_wine.dll", c"DllGetClassObject") }
        {
            // SAFETY: the arguments as this function received them.
            Some(g) => unsafe { g(clsid, iid, out) },
            None => {
                // SAFETY: out checked non-null.
                unsafe { *out = null_mut() };
                CLASS_E_CLASSNOTAVAILABLE
            }
        };
    };
    trace!("DllGetClassObject({kind:?})");
    // SAFETY: iid/out checked non-null.
    unsafe { query(new(ClassFactory { kind }), iid, out) }
}

#[unsafe(no_mangle)]
pub extern "system" fn DllCanUnloadNow() -> HRESULT {
    S_FALSE
}

/// Wine's registration, then its four classes pointed back at this DLL: Wine's
/// `uianimation_wine.dll` registers its own path, and COM would then load Wine's copy in every
/// later x64 process (vmmate_modrt::comreg).
#[cfg(windows)]
#[unsafe(no_mangle)]
pub extern "system" fn DllRegisterServer() -> HRESULT {
    type Register = unsafe extern "system" fn() -> HRESULT;
    // SAFETY: Wine's DllRegisterServer has this signature.
    let wine = unsafe { proc::<Register>("uianimation_wine.dll", c"DllRegisterServer") };
    // SAFETY: `wine` is that export (as an address).
    unsafe { vmmate_modrt::comreg::register_server("uianimation", wine.map(|f| f as usize)) }
}

//! The COM objects and exports (Windows targets). Each object is an `Obj<T>`: up to two
//! interface pointers (vtables), a reference count, the class's data. Interface slot 0 also
//! answers IUnknown, IInspectable and IAgileObject (every class here is agile, as Windows
//! declares them: marshaling_behavior(agile), threading(both)).
//!
//! A queue lives on one thread as a message-only window: TryEnqueue posts (once per batch) a
//! message to it, and that thread's message loop runs the work; timers are SetTimer timers of
//! the window; shutdown raises ShutdownStarting (deferrals hold it), runs what is left,
//! raises ShutdownCompleted, destroys the window and completes ShutdownQueueAsync's action.

use crate::logic::{self, Enqueued, Handlers, Life, Thread, ThreadMap};
use crate::sys::*;
use std::ffi::c_void;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, AtomicUsize, Ordering, fence};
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
struct Ref(*mut c_void);

// SAFETY: every object held through a Ref is agile: the delegates WinRT callers pass (CsWinRT
// and C++/WinRT delegates are agile, as DispatcherQueue requires of its callers) and this
// DLL's own objects (atomic reference counts, state behind mutexes).
unsafe impl Send for Ref {}
// SAFETY: as Send: a Ref only calls AddRef/Release/Invoke, which agile objects allow from any
// thread.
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

#[repr(C)]
struct HandlerVtbl {
    unk: UnkVtbl,
    invoke: unsafe extern "system" fn(*mut c_void) -> HRESULT,
}

#[repr(C)]
struct TypedHandlerVtbl {
    unk: UnkVtbl,
    invoke: unsafe extern "system" fn(*mut c_void, *mut c_void, *mut c_void) -> HRESULT,
}

#[repr(C)]
struct ActionDoneVtbl {
    unk: UnkVtbl,
    invoke: unsafe extern "system" fn(*mut c_void, *mut c_void, i32) -> HRESULT,
}

/// DispatcherQueueHandler::Invoke.
fn run_handler(h: &Ref) {
    // SAFETY: h is a DispatcherQueueHandler (TryEnqueue's argument type): IUnknown + Invoke().
    let hr = unsafe { ((**(h.0 as *mut *const HandlerVtbl)).invoke)(h.0) };
    if hr < 0 {
        trace!("work item failed: {:#x}", hr as u32);
    }
}

/// TypedEventHandler<S, A>::Invoke(sender, args).
fn raise(h: &Ref, sender: *mut c_void, args: *mut c_void) {
    // SAFETY: h is a TypedEventHandler (the event adder's argument type); sender and args are
    // live for the call (held by the caller) or null.
    let hr = unsafe { ((**(h.0 as *mut *const TypedHandlerVtbl)).invoke)(h.0, sender, args) };
    if hr < 0 {
        trace!("event handler failed: {:#x}", hr as u32);
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// An HSTRING copy of `s` into `*out`.
///
/// # Safety
/// `out` is null or writable.
unsafe fn hstring(s: &str, out: *mut *mut c_void) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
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

#[repr(C)]
struct Obj<T> {
    vt: [*const c_void; 2],
    refs: AtomicU32,
    d: T,
}

trait Class: Sized + 'static {
    const NAME: &'static str;
    /// The vtables of interface slots 0 and 1 (null: no slot 1).
    fn vt() -> [*const c_void; 2];
    /// The slot answering `iid` (IUnknown, IInspectable and IAgileObject: slot 0).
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

/// The object behind interface slot `I`'s pointer.
///
/// # Safety
/// `this` is slot `I` of a live `Obj<T>`.
unsafe fn obj<'a, T, const I: usize>(this: *mut c_void) -> &'a Obj<T> {
    // SAFETY: slot I is the I-th pointer of the object (the caller's contract).
    unsafe { &*((this as *mut *const c_void).sub(I) as *const Obj<T>) }
}

/// The data of the object a Ref holds by its slot 0 (a Ref made by `new::<T>` or a clone).
///
/// # Safety
/// `r` holds slot 0 of an `Obj<T>`.
unsafe fn data<T>(r: &Ref) -> &T {
    // SAFETY: the caller's contract; the reference keeps the object alive while r lives.
    unsafe { &obj::<T, 0>(r.0).d }
}

type QiFn = unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT;
type RefFn = unsafe extern "system" fn(*mut c_void) -> u32;
type IidsFn = unsafe extern "system" fn(*mut c_void, *mut u32, *mut *mut GUID) -> HRESULT;
type NameFn = unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> HRESULT;
type TrustFn = unsafe extern "system" fn(*mut c_void, *mut i32) -> HRESULT;
type OutFn = unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> HRESULT;
type VoidFn = unsafe extern "system" fn(*mut c_void) -> HRESULT;
type AddFn = unsafe extern "system" fn(*mut c_void, *mut c_void, *mut i64) -> HRESULT;
type RemoveFn = unsafe extern "system" fn(*mut c_void, i64) -> HRESULT;
type BoolOutFn = unsafe extern "system" fn(*mut c_void, *mut u8) -> HRESULT;

#[repr(C)]
struct Insp {
    qi: QiFn,
    add_ref: RefFn,
    release: RefFn,
    get_iids: IidsFn,
    get_name: NameFn,
    get_trust: TrustFn,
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
        let slot = if *iid == IID_IUNKNOWN || *iid == IID_IINSPECTABLE || *iid == IID_IAGILEOBJECT {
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

unsafe extern "system" fn get_name<T: Class>(_: *mut c_void, out: *mut *mut c_void) -> HRESULT {
    // SAFETY: out is the caller's out pointer (null checked in hstring).
    unsafe { hstring(T::NAME, out) }
}

unsafe extern "system" fn get_trust(_: *mut c_void, out: *mut i32) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }
    // SAFETY: checked non-null. BaseTrust.
    unsafe { *out = 0 };
    S_OK
}

const fn insp<T: Class, const I: usize>() -> Insp {
    Insp {
        qi: qi::<T, I>,
        add_ref: add_ref::<T, I>,
        release: release::<T, I>,
        get_iids,
        get_name: get_name::<T>,
        get_trust,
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

unsafe fn put<T>(out: *mut T, v: T) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }
    // SAFETY: checked non-null; writable (caller's contract).
    unsafe { *out = v };
    S_OK
}

fn thread_id() -> u32 {
    // SAFETY: no preconditions.
    unsafe { GetCurrentThreadId() }
}

// ---------------------------------------------------------------------------------------
// DispatcherQueue

const WM_RUN: u32 = WM_APP + 0x0d50;
const WM_TIMER_SYNC: u32 = WM_APP + 0x0d51;
const WM_SHUTDOWN: u32 = WM_APP + 0x0d52;
const WM_FINISH: u32 = WM_APP + 0x0d53;

struct Queue {
    tid: u32,
    hwnd: AtomicIsize,
    /// A thread of its own (CreateOnDedicatedThread, DQTYPE_THREAD_DEDICATED): its message
    /// loop ends with the shutdown.
    dedicated: bool,
    st: Mutex<QState>,
}

#[derive(Default)]
struct QState {
    /// The work and ShutdownQueueAsync actions it holds; closed when shut down (TryEnqueue
    /// answers false) or its thread ended.
    life: Life<Ref, Ref>,
    /// ShutdownQueueAsync was called.
    shutting: bool,
    /// ShutdownStarting's handlers are running (deferrals counted, finish waits).
    deferring: bool,
    deferrals: u32,
    starting: Handlers<Ref>,
    completed: Handlers<Ref>,
    /// Running timers (a reference each), by SetTimer id.
    timers: Vec<(usize, Ref)>,
}

impl Queue {
    fn hwnd(&self) -> HWND {
        self.hwnd.load(Ordering::Acquire) as HWND
    }

    fn post(&self, msg: u32, w: usize, l: isize) -> bool {
        let h = self.hwnd();
        // SAFETY: PostMessageW takes any window handle (a destroyed one fails cleanly).
        !h.is_null() && unsafe { PostMessageW(h, msg, w, l) } != 0
    }
}

#[repr(C)]
struct QueueVtbl {
    b: Insp,
    create_timer: OutFn,
    try_enqueue: unsafe extern "system" fn(*mut c_void, *mut c_void, *mut u8) -> HRESULT,
    try_enqueue_prio: unsafe extern "system" fn(*mut c_void, i32, *mut c_void, *mut u8) -> HRESULT,
    add_starting: AddFn,
    remove_starting: RemoveFn,
    add_completed: AddFn,
    remove_completed: RemoveFn,
}

#[repr(C)]
struct Queue2Vtbl {
    b: Insp,
    has_thread_access: BoolOutFn,
}

static QUEUE_VT: QueueVtbl = QueueVtbl {
    b: insp::<Queue, 0>(),
    create_timer: q_create_timer,
    try_enqueue: q_try_enqueue,
    try_enqueue_prio: q_try_enqueue_prio,
    add_starting: q_add_starting,
    remove_starting: q_remove_starting,
    add_completed: q_add_completed,
    remove_completed: q_remove_completed,
};

static QUEUE2_VT: Queue2Vtbl = Queue2Vtbl {
    b: insp::<Queue, 1>(),
    has_thread_access: q_has_thread_access,
};

impl Class for Queue {
    const NAME: &'static str = logic::CLASS_QUEUE;
    fn vt() -> [*const c_void; 2] {
        [vt_ptr(&QUEUE_VT), vt_ptr(&QUEUE2_VT)]
    }
    fn slot(iid: &GUID) -> Option<usize> {
        if *iid == IID_IDISPATCHERQUEUE {
            Some(0)
        } else if *iid == IID_IDISPATCHERQUEUE2 {
            Some(1)
        } else {
            None
        }
    }
}

/// The queue (slot 0) of `this`, a new reference.
///
/// # Safety
/// `this` is slot 0 of a live Obj<Queue>.
unsafe fn queue_ref(this: *mut c_void) -> Ref {
    // SAFETY: the caller's contract.
    unsafe { Ref::borrowed(this) }
}

unsafe extern "system" fn q_create_timer(this: *mut c_void, out: *mut *mut c_void) -> HRESULT {
    static NEXT: AtomicUsize = AtomicUsize::new(1);
    if out.is_null() {
        return E_POINTER;
    }
    let t = new(Timer {
        // SAFETY: this is slot 0 of a live queue (IDispatcherQueue's vtable).
        queue: unsafe { queue_ref(this) },
        id: NEXT.fetch_add(1, Ordering::Relaxed),
        st: Mutex::new(TState {
            interval: 0,
            repeating: true,
            running: false,
            tick: Handlers::default(),
        }),
    });
    // SAFETY: out checked non-null.
    unsafe { give(out, Some(t)) }
}

unsafe extern "system" fn q_try_enqueue(
    this: *mut c_void,
    h: *mut c_void,
    out: *mut u8,
) -> HRESULT {
    // SAFETY: forwarded as received.
    unsafe { q_try_enqueue_prio(this, logic::PRIORITY_NORMAL, h, out) }
}

unsafe extern "system" fn q_try_enqueue_prio(
    this: *mut c_void,
    priority: i32,
    h: *mut c_void,
    out: *mut u8,
) -> HRESULT {
    if h.is_null() {
        return E_INVALIDARG;
    }
    if out.is_null() {
        return E_POINTER;
    }
    // SAFETY: this is slot 0 of a live queue.
    let q = &unsafe { obj::<Queue, 0>(this) }.d;
    // SAFETY: h is the caller's DispatcherQueueHandler (non-null).
    let h = unsafe { Ref::borrowed(h) };
    let post = match lock(&q.st).life.enqueue(priority, h) {
        // SAFETY: out checked non-null.
        Enqueued::Refused => return unsafe { put(out, 0) },
        Enqueued::Joined => false,
        Enqueued::Post => true,
    };
    let ok = !post || q.post(WM_RUN, 0, 0);
    if !ok {
        lock(&q.st).life.post_failed();
    }
    // SAFETY: out checked non-null.
    unsafe { put(out, ok as u8) }
}

/// The handler list of the queue's ShutdownStarting (true) or ShutdownCompleted event.
fn queue_event(
    q: &Queue,
    starting: bool,
    f: impl FnOnce(&mut Handlers<Ref>) -> HRESULT,
) -> HRESULT {
    let mut s = lock(&q.st);
    f(if starting {
        &mut s.starting
    } else {
        &mut s.completed
    })
}

unsafe fn q_add(this: *mut c_void, h: *mut c_void, token: *mut i64, starting: bool) -> HRESULT {
    if h.is_null() {
        return E_INVALIDARG;
    }
    if token.is_null() {
        return E_POINTER;
    }
    // SAFETY: this is slot 0 of a live queue; h the caller's handler (non-null).
    let (q, h) = unsafe { (&obj::<Queue, 0>(this).d, Ref::borrowed(h)) };
    queue_event(q, starting, |l| {
        // SAFETY: token checked non-null.
        unsafe { put(token, l.add(h)) }
    })
}

unsafe fn q_remove(this: *mut c_void, token: i64, starting: bool) -> HRESULT {
    // SAFETY: this is slot 0 of a live queue.
    let q = &unsafe { obj::<Queue, 0>(this) }.d;
    let gone = {
        let mut s = lock(&q.st);
        if starting {
            s.starting.remove(token)
        } else {
            s.completed.remove(token)
        }
    };
    drop(gone);
    S_OK
}

unsafe extern "system" fn q_add_starting(
    this: *mut c_void,
    h: *mut c_void,
    t: *mut i64,
) -> HRESULT {
    // SAFETY: forwarded as received.
    unsafe { q_add(this, h, t, true) }
}
unsafe extern "system" fn q_remove_starting(this: *mut c_void, t: i64) -> HRESULT {
    // SAFETY: forwarded as received.
    unsafe { q_remove(this, t, true) }
}
unsafe extern "system" fn q_add_completed(
    this: *mut c_void,
    h: *mut c_void,
    t: *mut i64,
) -> HRESULT {
    // SAFETY: forwarded as received.
    unsafe { q_add(this, h, t, false) }
}
unsafe extern "system" fn q_remove_completed(this: *mut c_void, t: i64) -> HRESULT {
    // SAFETY: forwarded as received.
    unsafe { q_remove(this, t, false) }
}

unsafe extern "system" fn q_has_thread_access(this: *mut c_void, out: *mut u8) -> HRESULT {
    // SAFETY: this is slot 1 (IDispatcherQueue2) of a live queue.
    let q = &unsafe { obj::<Queue, 1>(this) }.d;
    // SAFETY: put checks out.
    unsafe { put(out, (q.tid == thread_id()) as u8) }
}

/// The queues by thread (a reference each), for GetForCurrentThread.
static THREADS: Mutex<ThreadMap<Ref>> = Mutex::new(ThreadMap::new());

fn queue_of_thread(tid: u32) -> Option<Ref> {
    lock(&THREADS).get(tid).cloned()
}

/// Takes a queue out of THREADS (by identity).
fn unregister(q: &Ref) {
    let mine = lock(&THREADS).remove_where(|_, x| x.0 == q.0);
    drop(mine);
}

/// How a retiring queue completes the ShutdownQueueAsync actions it holds.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Complete {
    /// Here, handlers included (an ordinary app call on an app thread).
    Now,
    /// Marked done here; the handlers run on a thread-pool thread. Thread exit runs inside
    /// DLL_THREAD_DETACH under the loader lock and WM_NCDESTROY can arrive there too, so a
    /// handler that waits on a thread start or exit (a C++/WinRT continuation) would deadlock
    /// if it ran here (review app-v7 M1).
    Later,
    /// Marked done, no handler runs (process exit: no app code runs any more).
    Never,
}

/// A queue whose thread ends, or whose window goes, without a shutdown (typical for
/// DQTYPE_THREAD_CURRENT): it closes, leaves THREADS (a reused thread id must not find it)
/// and completes the ShutdownQueueAsync actions it holds. No-op once closed.
fn retire(q: &Ref, how: Complete) {
    // SAFETY: q holds slot 0 of an Obj<Queue>.
    let d = unsafe { data::<Queue>(q) };
    let (left, actions, timers) = {
        let mut s = lock(&d.st);
        if s.life.closed() {
            return;
        }
        let left = s.life.close();
        (left, s.life.take_actions(), std::mem::take(&mut s.timers))
    };
    d.hwnd.store(0, Ordering::Release);
    unregister(q);
    for (_, t) in &timers {
        // SAFETY: the timers list holds Timer objects by slot 0.
        lock(&unsafe { data::<Timer>(t) }.st).running = false;
    }
    trace!("queue {:p}: retired without a shutdown ({how:?})", q.0);
    match how {
        Complete::Now => actions.iter().for_each(complete_action),
        Complete::Later => complete_later(actions),
        Complete::Never => actions.iter().for_each(|a| drop(mark_done(a))),
    }
    drop((left, timers));
}

/// Marks the actions done now and runs their completion handlers on a thread-pool thread
/// (the DLL holds a module reference until that callback returns). If no callback can be
/// queued the handlers do not run (the actions still read Completed).
fn complete_later(actions: Vec<Ref>) {
    let pending: Vec<(Ref, Ref)> = actions
        .iter()
        .filter_map(|a| mark_done(a).map(|h| (a.clone(), h)))
        .collect();
    drop(actions);
    if pending.is_empty() {
        return;
    }
    let mut m = null_mut();
    // SAFETY: the address is this DLL's code; m is a valid out pointer. Without
    // UNCHANGED_REFCOUNT the module gains a reference, given back when the callback returns.
    let pinned = unsafe {
        GetModuleHandleExW(
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS,
            complete_cb as *const u16,
            &mut m,
        )
    } != 0;
    if !pinned {
        trace!(
            "complete_later: no module reference; {} handlers dropped",
            pending.len()
        );
        return;
    }
    let ctx = Box::into_raw(Box::new((m, pending)));
    // SAFETY: complete_cb takes the box back; no callback environment (the default pool).
    if unsafe { TrySubmitThreadpoolCallback(complete_cb, ctx.cast(), std::ptr::null()) } == 0 {
        // SAFETY: not submitted: the box is still ours, and so is the module reference.
        let (m, pending) = *unsafe { Box::from_raw(ctx) };
        trace!(
            "complete_later: no thread-pool callback; {} handlers dropped",
            pending.len()
        );
        drop(pending);
        // SAFETY: the reference taken above.
        unsafe { FreeLibrary(m) };
    }
}

type Pending = (*mut c_void, Vec<(Ref, Ref)>);

unsafe extern "system" fn complete_cb(inst: *mut c_void, ctx: *mut c_void) {
    // SAFETY: ctx is the box complete_later submitted, handed over once.
    let (m, pending) = *unsafe { Box::from_raw(ctx.cast::<Pending>()) };
    for (a, h) in &pending {
        invoke_completed(h, a);
    }
    drop(pending);
    // SAFETY: inst is this callback's instance; m the reference complete_later took.
    unsafe { FreeLibraryWhenCallbackReturns(inst, m) };
}

/// Thread exit (std's TLS destructors run at DLL_THREAD_DETACH): a queue still registered for
/// this thread retires. The window itself goes with the thread (no WM_NCDESTROY is sent).
struct ExitHook;

impl Drop for ExitHook {
    fn drop(&mut self) {
        let Some(q) = queue_of_thread(thread_id()) else {
            return;
        };
        // At process exit (DLL_PROCESS_DETACH) no app code runs: the actions are marked done
        // but no handler runs. On a thread's exit the loader lock is held: handlers run later.
        // SAFETY: no preconditions.
        let exiting = unsafe { RtlDllShutdownInProgress() } != 0;
        retire(
            &q,
            if exiting {
                Complete::Never
            } else {
                Complete::Later
            },
        );
    }
}

thread_local! {
    static EXIT_HOOK: ExitHook = const { ExitHook };
}

fn module() -> *mut c_void {
    let mut h = null_mut();
    // SAFETY: the address is this DLL's code; h is a valid out pointer.
    unsafe {
        GetModuleHandleExW(
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
            wndproc as *const u16,
            &mut h,
        )
    };
    h
}

fn class_name() -> &'static [u16] {
    static NAME: OnceLock<Vec<u16>> = OnceLock::new();
    let n = NAME.get_or_init(|| wide("vmmate.DispatcherQueue"));
    static REGISTERED: OnceLock<()> = OnceLock::new();
    REGISTERED.get_or_init(|| {
        let c = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: 0,
            lpfnWndProc: Some(wndproc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: module(),
            hIcon: null_mut(),
            hCursor: null_mut(),
            hbrBackground: null_mut(),
            lpszMenuName: std::ptr::null(),
            lpszClassName: n.as_ptr(),
            hIconSm: null_mut(),
        };
        // SAFETY: c is a complete WNDCLASSEXW; the name outlives the process (static).
        // (A class already registered by an earlier load of this DLL is fine as it is.)
        unsafe { RegisterClassExW(&c) };
    });
    n
}

/// A queue of the calling thread (one per thread: RPC_E_WRONG_THREAD when it has one).
fn create_queue(dedicated: bool) -> Result<Ref, HRESULT> {
    let tid = thread_id();
    if queue_of_thread(tid).is_some() {
        return Err(RPC_E_WRONG_THREAD);
    }
    let name = class_name();
    // SAFETY: a message-only window of the registered class, created on this thread.
    let h = unsafe {
        CreateWindowExW(
            0,
            name.as_ptr(),
            std::ptr::null(),
            0,
            0,
            0,
            0,
            0,
            HWND_MESSAGE,
            null_mut(),
            module(),
            null_mut(),
        )
    };
    if h.is_null() {
        return Err(E_FAIL);
    }
    let q = new(Queue {
        tid,
        hwnd: AtomicIsize::new(h as isize),
        dedicated,
        st: Mutex::new(QState::default()),
    });
    // The window holds a reference, given back at WM_NCDESTROY.
    // SAFETY: h is this thread's window just created.
    unsafe { SetWindowLongPtrW(h, GWLP_USERDATA, q.clone().into_raw() as isize) };
    lock(&THREADS).insert(tid, q.clone());
    // Registers this thread's exit hook (a TLS destructor).
    EXIT_HOOK.with(|_| {});
    trace!("queue {:p} on its thread (dedicated: {dedicated})", q.0);
    Ok(q)
}

/// A queue on a thread of its own (CoInitialized as an STA unless DQTAT_COM_NONE), running
/// its message loop until the queue shuts down.
fn create_dedicated(apartment: i32) -> Result<Ref, HRESULT> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("DispatcherQueue".into())
        .spawn(move || {
            let cb = combase();
            let com = apartment != logic::DQTAT_COM_NONE
                && cb.is_some_and(|c| {
                    // SAFETY: CoInitializeEx on this new thread; no reserved pointer.
                    unsafe { (c.co_init)(null_mut(), COINIT_APARTMENTTHREADED) >= 0 }
                });
            let r = create_queue(true);
            let ok = r.is_ok();
            let _ = tx.send(r);
            if ok {
                // SAFETY: MSG is plain data; GetMessageW fills it.
                let mut m: MSG = unsafe { std::mem::zeroed() };
                // SAFETY: m is a valid MSG; the loop ends at WM_QUIT (0) or an error (-1).
                while unsafe { GetMessageW(&mut m, null_mut(), 0, 0) } > 0 {
                    // SAFETY: m was filled by GetMessageW.
                    unsafe {
                        TranslateMessage(&m);
                        DispatchMessageW(&m);
                    }
                }
            }
            if let (true, Some(c)) = (com, cb) {
                // SAFETY: balanced with the successful CoInitializeEx above.
                unsafe { (c.co_uninit)() };
            }
        })
        .map_err(|_| E_OUTOFMEMORY)?;
    rx.recv().unwrap_or(Err(E_FAIL))
}

unsafe extern "system" fn wndproc(h: HWND, m: u32, w: usize, l: isize) -> isize {
    // SAFETY: the user data is the queue reference create_queue stored (or 0).
    let qp = unsafe { GetWindowLongPtrW(h, GWLP_USERDATA) } as *mut c_void;
    if qp.is_null() {
        // SAFETY: default handling of a message of this window.
        return unsafe { DefWindowProcW(h, m, w, l) };
    }
    // A reference for the duration of the message (finish destroys the window, which gives
    // the window's own reference back).
    // SAFETY: qp is slot 0 of the live queue the window holds.
    let q = unsafe { Ref::borrowed(qp) };
    match m {
        WM_RUN => run_pending(&q),
        WM_TIMER => on_tick(&q, w),
        WM_TIMER_SYNC => timer_sync(&q, w),
        WM_SHUTDOWN => begin_shutdown(&q),
        WM_FINISH => finish(&q),
        WM_NCDESTROY => {
            // Destroyed without a shutdown (finish closes first): the queue retires. This can
            // be thread teardown (loader lock held): the handlers run on the pool.
            retire(&q, Complete::Later);
            // SAFETY: this window's user data, cleared before its reference goes.
            unsafe { SetWindowLongPtrW(h, GWLP_USERDATA, 0) };
            drop(Ref(qp));
            // SAFETY: as above.
            return unsafe { DefWindowProcW(h, m, w, l) };
        }
        // SAFETY: default handling of a message of this window.
        _ => return unsafe { DefWindowProcW(h, m, w, l) },
    }
    0
}

/// Runs the work enqueued so far (on the queue's thread).
fn run_pending(q: &Ref) {
    // SAFETY: q holds slot 0 of an Obj<Queue>.
    let d = unsafe { data::<Queue>(q) };
    let batch = lock(&d.st).life.batch();
    for h in &batch {
        run_handler(h);
    }
}

// ---------------------------------------------------------------------------------------
// Shutdown

/// Starts a shutdown on the queue's thread (WM_SHUTDOWN). The ShutdownQueueAsync actions are in
/// the queue's actions already (WM_SHUTDOWN carries no pointer).
fn begin_shutdown(q: &Ref) {
    // SAFETY: q holds slot 0 of an Obj<Queue>.
    let d = unsafe { data::<Queue>(q) };
    let first = {
        let mut s = lock(&d.st);
        if s.life.closed() {
            false
        } else {
            let first = !s.shutting;
            s.shutting = true;
            if first {
                s.deferring = true;
            }
            first
        }
    };
    if !first {
        return;
    }
    trace!("queue {:p}: shutdown starting", q.0);
    let handlers: Vec<Ref> = lock(&d.st).starting.iter().cloned().collect();
    for h in &handlers {
        let args = new(ShutdownArgs { queue: q.clone() });
        raise(h, q.0, args.0);
    }
    let now = {
        let mut s = lock(&d.st);
        s.deferring = false;
        s.deferrals == 0
    };
    if now {
        finish(q);
    }
}

/// The end of a shutdown (on the queue's thread): what is still queued runs, the actions read
/// Completed, ShutdownCompleted, timers stop, the thread loses its queue, the actions'
/// completion handlers run.
fn finish(q: &Ref) {
    // SAFETY: q holds slot 0 of an Obj<Queue>.
    let d = unsafe { data::<Queue>(q) };
    if lock(&d.st).life.closed() {
        return;
    }
    // Closed first, then the rest runs: work accepted up to the close runs.
    let left = lock(&d.st).life.close();
    for h in &left {
        run_handler(h);
    }
    // Completed before ShutdownCompleted is raised: a handler (or a thread it wakes) that reads
    // the action's status sees Completed (Wine's coremessaging tests, as on Windows). Only the
    // actions with a completion handler stay referenced here until it runs: the thread
    // ShutdownCompleted wakes may release its own references next.
    let actions = lock(&d.st).life.take_actions();
    let done: Vec<(Ref, Ref)> = actions
        .into_iter()
        .filter_map(|a| mark_done(&a).map(|h| (a, h)))
        .collect();
    let (completed, timers, starting) = {
        let mut s = lock(&d.st);
        (
            s.completed.take_all(),
            std::mem::take(&mut s.timers),
            s.starting.take_all(),
        )
    };
    // Each handler's reference goes as soon as it returns: the thread it wakes may release its
    // own last reference next.
    for h in completed {
        raise(&h, q.0, null_mut());
    }
    let hwnd = d.hwnd();
    for (id, t) in timers {
        // SAFETY: the queue's window (this thread's).
        unsafe { KillTimer(hwnd, id) };
        // SAFETY: the timers list holds Timer objects by slot 0.
        lock(&unsafe { data::<Timer>(&t) }.st).running = false;
    }
    drop((starting, left));
    unregister(q);
    d.hwnd.store(0, Ordering::Release);
    // SAFETY: the queue's window, destroyed on its own thread.
    unsafe { DestroyWindow(hwnd) };
    trace!("queue {:p}: shut down", q.0);
    for (a, h) in &done {
        invoke_completed(h, a);
    }
    if d.dedicated {
        // SAFETY: ends this (the dedicated) thread's message loop.
        unsafe { PostQuitMessage(0) };
    }
}

struct ShutdownArgs {
    queue: Ref,
}

#[repr(C)]
struct ArgsVtbl {
    b: Insp,
    get_deferral: OutFn,
}

static ARGS_VT: ArgsVtbl = ArgsVtbl {
    b: insp::<ShutdownArgs, 0>(),
    get_deferral: args_get_deferral,
};

impl Class for ShutdownArgs {
    const NAME: &'static str = logic::CLASS_SHUTDOWN_ARGS;
    fn vt() -> [*const c_void; 2] {
        [vt_ptr(&ARGS_VT), std::ptr::null()]
    }
    fn slot(iid: &GUID) -> Option<usize> {
        (*iid == IID_ISHUTDOWNSTARTINGEVENTARGS).then_some(0)
    }
}

unsafe extern "system" fn args_get_deferral(this: *mut c_void, out: *mut *mut c_void) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }
    // SAFETY: this is slot 0 of live ShutdownArgs.
    let a = &unsafe { obj::<ShutdownArgs, 0>(this) }.d;
    // SAFETY: the args hold the queue by slot 0.
    lock(&unsafe { data::<Queue>(&a.queue) }.st).deferrals += 1;
    let d = new(Deferral {
        queue: a.queue.clone(),
        done: AtomicBool::new(false),
    });
    // SAFETY: out checked non-null.
    unsafe { give(out, Some(d)) }
}

struct Deferral {
    queue: Ref,
    done: AtomicBool,
}

impl Deferral {
    fn complete(&self) {
        if self.done.swap(true, Ordering::AcqRel) {
            return;
        }
        // SAFETY: the deferral holds the queue by slot 0.
        let q = unsafe { data::<Queue>(&self.queue) };
        let post = {
            let mut s = lock(&q.st);
            s.deferrals = s.deferrals.saturating_sub(1);
            s.deferrals == 0 && !s.deferring && s.shutting && !s.life.closed()
        };
        if post {
            q.post(WM_FINISH, 0, 0);
        }
    }
}

impl Drop for Deferral {
    /// A deferral released without Complete completes (a shutdown never hangs on it).
    fn drop(&mut self) {
        self.complete();
    }
}

#[repr(C)]
struct DeferralVtbl {
    b: Insp,
    complete: VoidFn,
}

static DEFERRAL_VT: DeferralVtbl = DeferralVtbl {
    b: insp::<Deferral, 0>(),
    complete: deferral_complete,
};

static CLOSABLE_VT: DeferralVtbl = DeferralVtbl {
    b: insp::<Deferral, 1>(),
    complete: deferral_close,
};

impl Class for Deferral {
    const NAME: &'static str = logic::CLASS_DEFERRAL;
    fn vt() -> [*const c_void; 2] {
        [vt_ptr(&DEFERRAL_VT), vt_ptr(&CLOSABLE_VT)]
    }
    fn slot(iid: &GUID) -> Option<usize> {
        if *iid == IID_IDEFERRAL {
            Some(0)
        } else if *iid == IID_ICLOSABLE {
            Some(1)
        } else {
            None
        }
    }
}

unsafe extern "system" fn deferral_complete(this: *mut c_void) -> HRESULT {
    // SAFETY: this is slot 0 of a live Deferral.
    unsafe { obj::<Deferral, 0>(this) }.d.complete();
    S_OK
}

unsafe extern "system" fn deferral_close(this: *mut c_void) -> HRESULT {
    // SAFETY: this is slot 1 (IClosable) of a live Deferral.
    unsafe { obj::<Deferral, 1>(this) }.d.complete();
    S_OK
}

// ---------------------------------------------------------------------------------------
// IAsyncAction (ShutdownQueueAsync)

struct Action {
    id: u32,
    st: Mutex<AState>,
}

#[derive(Default)]
struct AState {
    done: bool,
    assigned: bool,
    handler: Option<Ref>,
}

fn new_action() -> Ref {
    static NEXT: AtomicU32 = AtomicU32::new(1);
    new(Action {
        id: NEXT.fetch_add(1, Ordering::Relaxed),
        st: Mutex::new(AState::default()),
    })
}

/// AsyncStatus.Completed.
const COMPLETED: i32 = 1;

fn complete_action(a: &Ref) {
    if let Some(h) = mark_done(a) {
        invoke_completed(&h, a);
    }
}

/// Sets the action done; returns its completion handler (if one is set) for the caller to run.
fn mark_done(a: &Ref) -> Option<Ref> {
    // SAFETY: actions are held by slot 0.
    let d = unsafe { data::<Action>(a) };
    let mut s = lock(&d.st);
    s.done = true;
    // Kept: get_Completed still answers it after completion.
    s.handler.clone()
}

fn invoke_completed(h: &Ref, a: &Ref) {
    // SAFETY: h is an AsyncActionCompletedHandler (put_Completed's argument); a is live.
    unsafe { ((**(h.0 as *mut *const ActionDoneVtbl)).invoke)(h.0, a.0, COMPLETED) };
}

#[repr(C)]
struct ActionVtbl {
    b: Insp,
    put_completed: unsafe extern "system" fn(*mut c_void, *mut c_void) -> HRESULT,
    get_completed: OutFn,
    get_results: VoidFn,
}

#[repr(C)]
struct InfoVtbl {
    b: Insp,
    get_id: unsafe extern "system" fn(*mut c_void, *mut u32) -> HRESULT,
    get_status: unsafe extern "system" fn(*mut c_void, *mut i32) -> HRESULT,
    get_error: unsafe extern "system" fn(*mut c_void, *mut i32) -> HRESULT,
    cancel: VoidFn,
    close: VoidFn,
}

static ACTION_VT: ActionVtbl = ActionVtbl {
    b: insp::<Action, 0>(),
    put_completed: action_put_completed,
    get_completed: action_get_completed,
    get_results: action_get_results,
};

static INFO_VT: InfoVtbl = InfoVtbl {
    b: insp::<Action, 1>(),
    get_id: info_get_id,
    get_status: info_get_status,
    get_error: info_get_error,
    cancel: info_nop,
    close: info_nop,
};

impl Class for Action {
    const NAME: &'static str = logic::CLASS_ASYNC_ACTION;
    fn vt() -> [*const c_void; 2] {
        [vt_ptr(&ACTION_VT), vt_ptr(&INFO_VT)]
    }
    fn slot(iid: &GUID) -> Option<usize> {
        if *iid == IID_IASYNCACTION {
            Some(0)
        } else if *iid == IID_IASYNCINFO {
            Some(1)
        } else {
            None
        }
    }
}

unsafe extern "system" fn action_put_completed(this: *mut c_void, h: *mut c_void) -> HRESULT {
    // SAFETY: this is slot 0 of a live Action.
    let d = &unsafe { obj::<Action, 0>(this) }.d;
    let run = {
        let mut s = lock(&d.st);
        if s.assigned {
            return E_ILLEGAL_DELEGATE_ASSIGNMENT;
        }
        s.assigned = true;
        if h.is_null() {
            return S_OK;
        }
        // SAFETY: h is the caller's handler (non-null).
        let r = unsafe { Ref::borrowed(h) };
        if s.done {
            Some(r)
        } else {
            s.handler = Some(r);
            None
        }
    };
    if let Some(r) = run {
        // SAFETY: r is an AsyncActionCompletedHandler; this is the live action.
        unsafe { ((**(r.0 as *mut *const ActionDoneVtbl)).invoke)(r.0, this, COMPLETED) };
    }
    S_OK
}

unsafe extern "system" fn action_get_completed(
    this: *mut c_void,
    out: *mut *mut c_void,
) -> HRESULT {
    // SAFETY: this is slot 0 of a live Action.
    let d = &unsafe { obj::<Action, 0>(this) }.d;
    let h = lock(&d.st).handler.clone();
    // SAFETY: give checks out.
    unsafe { give(out, h) }
}

unsafe extern "system" fn action_get_results(this: *mut c_void) -> HRESULT {
    // SAFETY: this is slot 0 of a live Action.
    let d = &unsafe { obj::<Action, 0>(this) }.d;
    if lock(&d.st).done {
        S_OK
    } else {
        E_ILLEGAL_METHOD_CALL
    }
}

unsafe extern "system" fn info_get_id(this: *mut c_void, out: *mut u32) -> HRESULT {
    // SAFETY: this is slot 1 (IAsyncInfo) of a live Action; put checks out.
    unsafe { put(out, obj::<Action, 1>(this).d.id) }
}

unsafe extern "system" fn info_get_status(this: *mut c_void, out: *mut i32) -> HRESULT {
    // SAFETY: this is slot 1 of a live Action.
    let done = lock(&unsafe { obj::<Action, 1>(this) }.d.st).done;
    // SAFETY: put checks out. Started (0) or Completed.
    unsafe { put(out, if done { COMPLETED } else { 0 }) }
}

unsafe extern "system" fn info_get_error(_: *mut c_void, out: *mut i32) -> HRESULT {
    // SAFETY: put checks out.
    unsafe { put(out, S_OK) }
}

unsafe extern "system" fn info_nop(_: *mut c_void) -> HRESULT {
    S_OK
}

// ---------------------------------------------------------------------------------------
// DispatcherQueueController

struct Controller {
    queue: Ref,
}

#[repr(C)]
struct ControllerVtbl {
    b: Insp,
    get_queue: OutFn,
    shutdown: OutFn,
}

static CONTROLLER_VT: ControllerVtbl = ControllerVtbl {
    b: insp::<Controller, 0>(),
    get_queue: ctl_get_queue,
    shutdown: ctl_shutdown,
};

impl Class for Controller {
    const NAME: &'static str = logic::CLASS_CONTROLLER;
    fn vt() -> [*const c_void; 2] {
        [vt_ptr(&CONTROLLER_VT), std::ptr::null()]
    }
    fn slot(iid: &GUID) -> Option<usize> {
        (*iid == IID_IDISPATCHERQUEUECONTROLLER).then_some(0)
    }
}

unsafe extern "system" fn ctl_get_queue(this: *mut c_void, out: *mut *mut c_void) -> HRESULT {
    // SAFETY: this is slot 0 of a live Controller; give checks out.
    unsafe { give(out, Some(obj::<Controller, 0>(this).d.queue.clone())) }
}

unsafe extern "system" fn ctl_shutdown(this: *mut c_void, out: *mut *mut c_void) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }
    // SAFETY: this is slot 0 of a live Controller.
    let q = &unsafe { obj::<Controller, 0>(this) }.d.queue;
    // SAFETY: the controller holds its queue by slot 0.
    let d = unsafe { data::<Queue>(q) };
    let action = new_action();
    // From any thread, the queue's own included: the action is Started on return and the
    // shutdown runs from the queue's message loop, after the work queued before it (Wine's
    // coremessaging tests, as on Windows). The action waits in the queue (finish or retire
    // completes it); WM_SHUTDOWN carries no pointer, so one the closed queue never dispatches
    // loses nothing.
    let now = lock(&d.st).life.request_shutdown(action.clone());
    if let Some(a) = now {
        complete_action(&a);
    } else if !d.post(WM_SHUTDOWN, 0, 0) {
        if d.tid == thread_id() && !d.hwnd().is_null() {
            // The queue's own thread with a live window whose message queue is full: shut down
            // here rather than lose a healthy queue (the action is in the queue's actions).
            begin_shutdown(q);
        } else {
            // The window is gone without a close seen here (its thread ended): retire.
            retire(q, Complete::Now);
        }
        // A close between the request and the failed post completed it already, or the
        // retire did; one still held (a race with a closing finish) completes there.
    }
    // SAFETY: out checked non-null.
    unsafe { give(out, Some(action)) }
}

// ---------------------------------------------------------------------------------------
// DispatcherQueueTimer

struct Timer {
    queue: Ref,
    id: usize,
    st: Mutex<TState>,
}

struct TState {
    interval: i64,
    repeating: bool,
    running: bool,
    tick: Handlers<Ref>,
}

#[repr(C)]
struct TimerVtbl {
    b: Insp,
    get_interval: unsafe extern "system" fn(*mut c_void, *mut i64) -> HRESULT,
    put_interval: unsafe extern "system" fn(*mut c_void, i64) -> HRESULT,
    get_running: BoolOutFn,
    get_repeating: BoolOutFn,
    put_repeating: unsafe extern "system" fn(*mut c_void, u8) -> HRESULT,
    start: VoidFn,
    stop: VoidFn,
    add_tick: AddFn,
    remove_tick: RemoveFn,
}

static TIMER_VT: TimerVtbl = TimerVtbl {
    b: insp::<Timer, 0>(),
    get_interval: t_get_interval,
    put_interval: t_put_interval,
    get_running: t_get_running,
    get_repeating: t_get_repeating,
    put_repeating: t_put_repeating,
    start: t_start,
    stop: t_stop,
    add_tick: t_add_tick,
    remove_tick: t_remove_tick,
};

impl Class for Timer {
    const NAME: &'static str = logic::CLASS_TIMER;
    fn vt() -> [*const c_void; 2] {
        [vt_ptr(&TIMER_VT), std::ptr::null()]
    }
    fn slot(iid: &GUID) -> Option<usize> {
        (*iid == IID_IDISPATCHERQUEUETIMER).then_some(0)
    }
}

/// # Safety
/// `this` is slot 0 of a live Timer.
unsafe fn timer<'a>(this: *mut c_void) -> &'a Timer {
    // SAFETY: the caller's contract.
    &unsafe { obj::<Timer, 0>(this) }.d
}

unsafe extern "system" fn t_get_interval(this: *mut c_void, out: *mut i64) -> HRESULT {
    // SAFETY: this is a live Timer (its vtable); put checks out.
    unsafe { put(out, lock(&timer(this).st).interval) }
}

unsafe extern "system" fn t_put_interval(this: *mut c_void, v: i64) -> HRESULT {
    if v < 0 {
        return E_INVALIDARG;
    }
    // SAFETY: this is a live Timer.
    let t = unsafe { timer(this) };
    let running = {
        let mut s = lock(&t.st);
        s.interval = v;
        s.running
    };
    if running {
        // SAFETY: the timer holds its queue by slot 0.
        unsafe { data::<Queue>(&t.queue) }.post(WM_TIMER_SYNC, t.id, 0);
    }
    S_OK
}

unsafe extern "system" fn t_get_running(this: *mut c_void, out: *mut u8) -> HRESULT {
    // SAFETY: this is a live Timer; put checks out.
    unsafe { put(out, lock(&timer(this).st).running as u8) }
}

unsafe extern "system" fn t_get_repeating(this: *mut c_void, out: *mut u8) -> HRESULT {
    // SAFETY: this is a live Timer; put checks out.
    unsafe { put(out, lock(&timer(this).st).repeating as u8) }
}

unsafe extern "system" fn t_put_repeating(this: *mut c_void, v: u8) -> HRESULT {
    // SAFETY: this is a live Timer.
    lock(&unsafe { timer(this) }.st).repeating = v != 0;
    S_OK
}

unsafe extern "system" fn t_start(this: *mut c_void) -> HRESULT {
    // SAFETY: this is a live Timer.
    let t = unsafe { timer(this) };
    // SAFETY: the timer holds its queue by slot 0.
    let q = unsafe { data::<Queue>(&t.queue) };
    {
        let mut s = lock(&q.st);
        if s.life.closed() {
            return S_OK;
        }
        lock(&t.st).running = true;
        if !s.timers.iter().any(|(id, _)| *id == t.id) {
            // SAFETY: this is slot 0 of the live timer.
            s.timers.push((t.id, unsafe { Ref::borrowed(this) }));
        }
    }
    q.post(WM_TIMER_SYNC, t.id, 0);
    S_OK
}

unsafe extern "system" fn t_stop(this: *mut c_void) -> HRESULT {
    // SAFETY: this is a live Timer.
    let t = unsafe { timer(this) };
    lock(&t.st).running = false;
    // SAFETY: the timer holds its queue by slot 0.
    unsafe { data::<Queue>(&t.queue) }.post(WM_TIMER_SYNC, t.id, 0);
    S_OK
}

unsafe extern "system" fn t_add_tick(
    this: *mut c_void,
    h: *mut c_void,
    token: *mut i64,
) -> HRESULT {
    if h.is_null() {
        return E_INVALIDARG;
    }
    if token.is_null() {
        return E_POINTER;
    }
    // SAFETY: this is a live Timer; h the caller's handler (non-null).
    let (t, h) = unsafe { (timer(this), Ref::borrowed(h)) };
    let tok = lock(&t.st).tick.add(h);
    // SAFETY: token checked non-null.
    unsafe { put(token, tok) }
}

unsafe extern "system" fn t_remove_tick(this: *mut c_void, token: i64) -> HRESULT {
    // SAFETY: this is a live Timer.
    let gone = lock(&unsafe { timer(this) }.st).tick.remove(token);
    drop(gone);
    S_OK
}

/// The running timer `id` of the queue (a new reference).
fn queue_timer(d: &Queue, id: usize) -> Option<Ref> {
    lock(&d.st)
        .timers
        .iter()
        .find(|(t, _)| *t == id)
        .map(|(_, r)| r.clone())
}

fn drop_timer(d: &Queue, id: usize) {
    let gone = {
        let mut s = lock(&d.st);
        s.timers
            .iter()
            .position(|(t, _)| *t == id)
            .map(|i| s.timers.remove(i))
    };
    drop(gone);
}

/// Brings the window's SetTimer state in line with the timer's (on the queue's thread).
fn timer_sync(q: &Ref, id: usize) {
    // SAFETY: q holds slot 0 of a queue.
    let d = unsafe { data::<Queue>(q) };
    let Some(t) = queue_timer(d, id) else {
        return;
    };
    let (running, ms) = {
        // SAFETY: the timers list holds Timer objects by slot 0.
        let s = lock(&unsafe { data::<Timer>(&t) }.st);
        (s.running, logic::timer_ms(s.interval))
    };
    let h = d.hwnd();
    if running {
        // SAFETY: the queue's window, on its thread.
        unsafe { SetTimer(h, id, ms, std::ptr::null()) };
    } else {
        // SAFETY: as above.
        unsafe { KillTimer(h, id) };
        drop_timer(d, id);
    }
}

fn on_tick(q: &Ref, id: usize) {
    // SAFETY: q holds slot 0 of a queue.
    let d = unsafe { data::<Queue>(q) };
    let h = d.hwnd();
    let Some(t) = queue_timer(d, id) else {
        // SAFETY: a stray timer of the queue's window.
        unsafe { KillTimer(h, id) };
        return;
    };
    // SAFETY: the timers list holds Timer objects by slot 0.
    let td = unsafe { data::<Timer>(&t) };
    let handlers: Vec<Ref> = {
        let mut s = lock(&td.st);
        if !s.running {
            drop(s);
            // SAFETY: the queue's window, on its thread.
            unsafe { KillTimer(h, id) };
            drop_timer(d, id);
            return;
        }
        if !s.repeating {
            s.running = false;
        }
        s.tick.iter().cloned().collect()
    };
    if !lock(&td.st).running {
        // SAFETY: as above.
        unsafe { KillTimer(h, id) };
        drop_timer(d, id);
    }
    for hd in &handlers {
        raise(hd, t.0, null_mut());
    }
}

// ---------------------------------------------------------------------------------------
// Activation factories

struct QueueFactory;
struct ControllerFactory;

#[repr(C)]
struct FactoryVtbl {
    b: Insp,
    activate: OutFn,
}

#[repr(C)]
struct StaticsVtbl {
    b: Insp,
    call: OutFn,
}

unsafe extern "system" fn activate(_: *mut c_void, out: *mut *mut c_void) -> HRESULT {
    if !out.is_null() {
        // SAFETY: checked non-null.
        unsafe { *out = null_mut() };
    }
    E_NOTIMPL
}

static QF_VT: FactoryVtbl = FactoryVtbl {
    b: insp::<QueueFactory, 0>(),
    activate,
};
static QF_STATICS_VT: StaticsVtbl = StaticsVtbl {
    b: insp::<QueueFactory, 1>(),
    call: get_for_current_thread,
};
static CF_VT: FactoryVtbl = FactoryVtbl {
    b: insp::<ControllerFactory, 0>(),
    activate,
};
static CF_STATICS_VT: StaticsVtbl = StaticsVtbl {
    b: insp::<ControllerFactory, 1>(),
    call: create_on_dedicated_thread,
};

impl Class for QueueFactory {
    const NAME: &'static str = logic::CLASS_QUEUE;
    fn vt() -> [*const c_void; 2] {
        [vt_ptr(&QF_VT), vt_ptr(&QF_STATICS_VT)]
    }
    fn slot(iid: &GUID) -> Option<usize> {
        if *iid == IID_IACTIVATIONFACTORY {
            Some(0)
        } else if *iid == IID_IDISPATCHERQUEUESTATICS {
            Some(1)
        } else {
            None
        }
    }
}

impl Class for ControllerFactory {
    const NAME: &'static str = logic::CLASS_CONTROLLER;
    fn vt() -> [*const c_void; 2] {
        [vt_ptr(&CF_VT), vt_ptr(&CF_STATICS_VT)]
    }
    fn slot(iid: &GUID) -> Option<usize> {
        if *iid == IID_IACTIVATIONFACTORY {
            Some(0)
        } else if *iid == IID_IDISPATCHERQUEUECONTROLLERSTATICS {
            Some(1)
        } else {
            None
        }
    }
}

/// IDispatcherQueueStatics::GetForCurrentThread: the calling thread's queue, or null.
unsafe extern "system" fn get_for_current_thread(_: *mut c_void, out: *mut *mut c_void) -> HRESULT {
    let q = queue_of_thread(thread_id());
    trace!("GetForCurrentThread: {:?}", q.as_ref().map(|q| q.0));
    // SAFETY: give checks out.
    unsafe { give(out, q) }
}

/// IDispatcherQueueControllerStatics::CreateOnDedicatedThread.
unsafe extern "system" fn create_on_dedicated_thread(
    _: *mut c_void,
    out: *mut *mut c_void,
) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }
    match create_dedicated(logic::DQTAT_COM_NONE) {
        // SAFETY: out checked non-null.
        Ok(q) => unsafe { give(out, Some(new(Controller { queue: q }))) },
        Err(hr) => {
            // SAFETY: out checked non-null.
            unsafe { *out = null_mut() };
            hr
        }
    }
}

// ---------------------------------------------------------------------------------------
// Exports

/// `DispatcherQueueOptions`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct DispatcherQueueOptions {
    pub size: u32,
    pub thread_type: i32,
    pub apartment: i32,
}

/// # Safety
/// `out` is null or writable.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn CreateDispatcherQueueController(
    options: DispatcherQueueOptions,
    out: *mut *mut c_void,
) -> HRESULT {
    trace!(
        "CreateDispatcherQueueController(size {}, type {}, apartment {})",
        options.size, options.thread_type, options.apartment
    );
    if out.is_null() {
        return E_POINTER;
    }
    // Invalid options leave *out as it was (Wine's coremessaging tests, as on Windows).
    let Some(thread) = logic::check_options(options.size, options.thread_type, options.apartment)
    else {
        return E_INVALIDARG;
    };
    // SAFETY: out checked non-null.
    unsafe { *out = null_mut() };
    let q = match thread {
        Thread::Current => create_queue(false),
        Thread::Dedicated(apartment) => create_dedicated(apartment),
    };
    match q {
        // SAFETY: out checked non-null.
        Ok(q) => unsafe { give(out, Some(new(Controller { queue: q }))) },
        Err(hr) => hr,
    }
}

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
    static QF: OnceLock<Ref> = OnceLock::new();
    static CF: OnceLock<Ref> = OnceLock::new();
    let f = match logic::factory_for(name) {
        Some(logic::Factory::Queue) => QF.get_or_init(|| new(QueueFactory)).clone(),
        Some(logic::Factory::Controller) => CF.get_or_init(|| new(ControllerFactory)).clone(),
        None => {
            trace!(
                "DllGetActivationFactory({}): Wine's",
                String::from_utf16_lossy(name)
            );
            // SAFETY: Wine's DllGetActivationFactory has this signature.
            return match unsafe {
                proc::<GetFactory>("coremessaging_wine.dll", c"DllGetActivationFactory")
            } {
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

#[cfg(test)]
mod tests {
    //! Windows-target tests (run under Wine: CARGO_TARGET_X86_64_PC_WINDOWS_GNU_RUNNER=wine).
    //! Each case is one Wine coremessaging.c expectation the face missed.
    use super::*;
    use std::sync::atomic::{AtomicI32, AtomicPtr};

    static ACTION: AtomicPtr<c_void> = AtomicPtr::new(null_mut());
    /// The ACTION's status when ShutdownCompleted ran: -1 not run, 0 Started, 1 Completed.
    static SEEN: AtomicI32 = AtomicI32::new(-1);

    unsafe extern "system" fn h_qi(
        _: *mut c_void,
        _: *const GUID,
        out: *mut *mut c_void,
    ) -> HRESULT {
        // SAFETY: the caller's out pointer.
        unsafe { *out = null_mut() };
        0x8000_4002_u32 as i32
    }
    unsafe extern "system" fn h_ref(_: *mut c_void) -> u32 {
        1
    }
    unsafe extern "system" fn h_invoke(_: *mut c_void, _: *mut c_void, _: *mut c_void) -> HRESULT {
        let a = ACTION.load(Ordering::Acquire);
        SEEN.store(
            if a.is_null() { -2 } else { done(a) as i32 },
            Ordering::Release,
        );
        S_OK
    }
    /// Work that holds its queue until GATE opens (so a dedicated queue cannot shut down before the
    /// test has stored ACTION).
    static GATE: AtomicBool = AtomicBool::new(false);
    unsafe extern "system" fn w_invoke(_: *mut c_void) -> HRESULT {
        for _ in 0..500 {
            if GATE.load(Ordering::Acquire) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        S_OK
    }
    static W_VT: HandlerVtbl = HandlerVtbl {
        unk: UnkVtbl {
            qi: h_qi,
            add_ref: h_ref,
            release: h_ref,
        },
        invoke: w_invoke,
    };
    #[repr(C)]
    struct Work {
        _vt: *const HandlerVtbl,
    }
    // SAFETY: a static object with a static vtable.
    unsafe impl Sync for Work {}
    static WORK: Work = Work { _vt: &W_VT };
    static H_VT: TypedHandlerVtbl = TypedHandlerVtbl {
        unk: UnkVtbl {
            qi: h_qi,
            add_ref: h_ref,
            release: h_ref,
        },
        invoke: h_invoke,
    };
    #[repr(C)]
    struct Handler {
        _vt: *const TypedHandlerVtbl,
    }
    // SAFETY: a static object with a static vtable.
    unsafe impl Sync for Handler {}
    static HANDLER: Handler = Handler { _vt: &H_VT };

    fn opts(size: u32, thread_type: i32, apartment: i32) -> DispatcherQueueOptions {
        DispatcherQueueOptions {
            size,
            thread_type,
            apartment,
        }
    }

    fn done(action: *mut c_void) -> bool {
        // SAFETY: a live action (slot 0) handed out by ctl_shutdown.
        let a = unsafe { Ref::borrowed(action) };
        // SAFETY: a holds slot 0 of an Obj<Action>.
        lock(&unsafe { data::<Action>(&a) }.st).done
    }

    /// Controller -> (its queue, the ShutdownQueueAsync action), with HANDLER on the queue's
    /// ShutdownCompleted.
    fn shut_down(ctl: *mut c_void) -> (Ref, *mut c_void) {
        let (mut q, mut a, mut token, mut queued) = (null_mut(), null_mut(), 0i64, 0u8);
        ACTION.store(null_mut(), Ordering::Release);
        GATE.store(false, Ordering::Release);
        // SAFETY: ctl is a live controller; the out pointers are valid.
        unsafe {
            assert_eq!(ctl_get_queue(ctl, &mut q), S_OK);
            let h = &HANDLER as *const Handler as *mut c_void;
            assert_eq!(q_add_completed(q, h, &mut token), S_OK);
            let w = &WORK as *const Work as *mut c_void;
            assert_eq!(q_try_enqueue(q, w, &mut queued), S_OK);
            assert_eq!(queued, 1);
            SEEN.store(-1, Ordering::Release);
            assert_eq!(ctl_shutdown(ctl, &mut a), S_OK);
        }
        ACTION.store(a, Ordering::Release);
        GATE.store(true, Ordering::Release);
        (Ref(q), a)
    }

    #[test]
    fn invalid_options_leave_the_out_pointer() {
        let mut out = 0xdead_beef_usize as *mut c_void;
        // SAFETY: out is a valid out pointer.
        let hr = unsafe { CreateDispatcherQueueController(opts(0, 0, 0), &mut out) };
        assert_eq!(hr, E_INVALIDARG);
        assert_eq!(out as usize, 0xdead_beef, "coremessaging.c:361");
    }

    #[test]
    fn shutdown_is_asynchronous_and_completes_before_shutdown_completed() {
        // The current thread: any apartment value; ShutdownQueueAsync returns Started and the
        // shutdown runs from this thread's message loop (coremessaging.c:391-394).
        let mut ctl = null_mut();
        let apartment = 0xdead_beef_u32 as i32;
        let options = opts(logic::OPTIONS_SIZE, logic::DQTYPE_THREAD_CURRENT, apartment);
        // SAFETY: ctl is a valid out pointer.
        let hr = unsafe { CreateDispatcherQueueController(options, &mut ctl) };
        assert_eq!(hr, S_OK);
        let ctl = Ref(ctl);
        let (q, a) = shut_down(ctl.0);
        let action = Ref(a);
        assert!(!done(action.0), "Started on return");
        assert_eq!(
            SEEN.load(Ordering::Acquire),
            -1,
            "nothing ran before the loop"
        );
        // SAFETY: MSG is plain data.
        let mut m: MSG = unsafe { std::mem::zeroed() };
        // SAFETY: m is a valid MSG; WM_SHUTDOWN is in this thread's queue, so GetMessageW returns.
        while unsafe { GetMessageW(&mut m, null_mut(), 0, 0) } > 0 {
            // SAFETY: m was filled by GetMessageW.
            unsafe { DispatchMessageW(&m) };
            if m.message == WM_SHUTDOWN {
                break;
            }
        }
        assert!(done(action.0));
        assert_eq!(
            SEEN.load(Ordering::Acquire),
            1,
            "Completed when ShutdownCompleted ran"
        );
        drop((q, action, ctl));

        // A dedicated thread: the action reads Completed by the time ShutdownCompleted runs
        // (coremessaging.c:396-397, 511).
        let mut ctl = null_mut();
        let options = opts(
            logic::OPTIONS_SIZE,
            logic::DQTYPE_THREAD_DEDICATED,
            logic::DQTAT_COM_STA,
        );
        // SAFETY: ctl is a valid out pointer.
        let hr = unsafe { CreateDispatcherQueueController(options, &mut ctl) };
        assert_eq!(hr, S_OK);
        let ctl = Ref(ctl);
        let (q, a) = shut_down(ctl.0);
        let action = Ref(a);
        for _ in 0..500 {
            if SEEN.load(Ordering::Acquire) != -1 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(
            SEEN.load(Ordering::Acquire),
            1,
            "Completed when ShutdownCompleted ran"
        );
        drop((q, action, ctl));
    }

    #[test]
    fn a_thread_that_ends_before_pumping_completes_its_shutdown() {
        // ShutdownQueueAsync on the queue's thread, which then ends without a message loop: the
        // queue retires at thread exit and the action completes (on the pool: loader lock).
        let a = std::thread::spawn(|| {
            let (mut ctl, mut a) = (null_mut(), null_mut());
            let options = opts(logic::OPTIONS_SIZE, logic::DQTYPE_THREAD_CURRENT, 0);
            // SAFETY: valid out pointers; ctl is the controller just made.
            unsafe {
                assert_eq!(CreateDispatcherQueueController(options, &mut ctl), S_OK);
                assert_eq!(ctl_shutdown(ctl, &mut a), S_OK);
                drop(Ref(ctl));
            }
            assert!(!done(a), "Started on return");
            a as usize
        })
        .join()
        .unwrap() as *mut c_void;
        let action = Ref(a);
        for _ in 0..500 {
            if done(action.0) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(done(action.0), "completed at thread exit");
    }
}

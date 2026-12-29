//! The PackageManager object and its activation factory (Windows faces).

use crate::{CLASS_NAME, Guid, IID_IACTIVATIONFACTORY, IIDS, METHOD_SLOTS, Qi, qi, serves};
use core::ffi::c_void;
use core::ptr::null_mut;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU32, Ordering};

type Hresult = i32;
const S_OK: Hresult = 0;
const S_FALSE: Hresult = 1;
const E_NOTIMPL: Hresult = 0x8000_4001_u32 as i32;
const E_NOINTERFACE: Hresult = 0x8000_4002_u32 as i32;
const E_POINTER: Hresult = 0x8000_4003_u32 as i32;
const E_OUTOFMEMORY: Hresult = 0x8007_000e_u32 as i32;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetModuleHandleW(name: *const u16) -> *mut c_void;
    fn LoadLibraryW(name: *const u16) -> *mut c_void;
    fn GetProcAddress(m: *mut c_void, name: *const u8) -> *mut c_void;
}

type CreateString = unsafe extern "system" fn(*const u16, u32, *mut *mut c_void) -> Hresult;
type RawBuffer = unsafe extern "system" fn(*mut c_void, *mut u32) -> *const u16;
type TaskAlloc = unsafe extern "system" fn(usize) -> *mut c_void;

struct Combase {
    create_string: CreateString,
    raw_buffer: RawBuffer,
    task_alloc: TaskAlloc,
}

fn combase() -> Option<&'static Combase> {
    static C: OnceLock<Option<Combase>> = OnceLock::new();
    C.get_or_init(|| {
        let name: Vec<u16> = "combase.dll\0".encode_utf16().collect();
        // SAFETY: a NUL-terminated module name; combase is loaded in any WinRT caller.
        let m = unsafe {
            let h = GetModuleHandleW(name.as_ptr());
            if h.is_null() {
                LoadLibraryW(name.as_ptr())
            } else {
                h
            }
        };
        if m.is_null() {
            return None;
        }
        let get = |s: &[u8]| {
            // SAFETY: a NUL-terminated export name in a loaded module.
            let p = unsafe { GetProcAddress(m, s.as_ptr()) };
            (!p.is_null()).then_some(p)
        };
        let (cs, rb, ta) = (
            get(b"WindowsCreateString\0")?,
            get(b"WindowsGetStringRawBuffer\0")?,
            get(b"CoTaskMemAlloc\0")?,
        );
        // SAFETY: each export has the documented signature named by its type.
        unsafe {
            Some(Combase {
                create_string: core::mem::transmute::<*mut c_void, CreateString>(cs),
                raw_buffer: core::mem::transmute::<*mut c_void, RawBuffer>(rb),
                task_alloc: core::mem::transmute::<*mut c_void, TaskAlloc>(ta),
            })
        }
    })
    .as_ref()
}

fn tracing() -> bool {
    static T: OnceLock<bool> = OnceLock::new();
    *T.get_or_init(|| {
        std::env::var_os("VMMATE_APPX_TRACE").is_some_and(|v| v != "0")
            || std::env::var("WINEDEBUG").is_ok_and(|v| v.contains("appx"))
    })
}

macro_rules! trace {
    ($($a:tt)*) => {
        if tracing() {
            eprintln!("vmmate-appx: {}", format!($($a)*));
        }
    };
}

/// One interface pointer of the object: the vtable and a back pointer.
#[repr(C)]
struct Iface {
    vtbl: *const Vtbl,
    obj: *const Obj,
    /// Index into IIDS of the interface this pointer is (0 also serves as the primary
    /// interface: IUnknown, IInspectable and IAgileObject answer `ifaces[0]`).
    index: usize,
}

#[repr(C)]
struct Vtbl {
    query_interface:
        unsafe extern "system" fn(*mut Iface, *const Guid, *mut *mut c_void) -> Hresult,
    add_ref: unsafe extern "system" fn(*mut Iface) -> u32,
    release: unsafe extern "system" fn(*mut Iface) -> u32,
    get_iids: unsafe extern "system" fn(*mut Iface, *mut u32, *mut *mut Guid) -> Hresult,
    get_runtime_class_name: unsafe extern "system" fn(*mut Iface, *mut *mut c_void) -> Hresult,
    get_trust_level: unsafe extern "system" fn(*mut Iface, *mut i32) -> Hresult,
    methods: [unsafe extern "system" fn(*mut Iface) -> Hresult; METHOD_SLOTS],
}

struct Obj {
    ifaces: [Iface; IIDS.len()],
    refs: AtomicU32,
}

// SAFETY: the object is agile (IAgileObject): its state is the atomic count; the vtables and the
// interface table are immutable after construction.
unsafe impl Send for Obj {}
// SAFETY: as above.
unsafe impl Sync for Obj {}

/// One method stub per slot, so a trace names the method called.
macro_rules! stubs {
    ($($n:literal)*) => {
        [$({
            unsafe extern "system" fn s(this: *mut Iface) -> Hresult {
                // SAFETY: `this` is one of our interface pointers (the caller's contract).
                let i = unsafe { (*this).index };
                trace!("{} method {} (vtable slot {}) -> E_NOTIMPL", IIDS.get(i).map_or("?", |x| x.0), $n, $n + 6);
                E_NOTIMPL
            }
            s as unsafe extern "system" fn(*mut Iface) -> Hresult
        }),*]
    };
}

static VTBL: Vtbl = Vtbl {
    query_interface: pm_qi,
    add_ref: pm_add_ref,
    release: pm_release,
    get_iids: pm_get_iids,
    get_runtime_class_name: pm_class_name,
    get_trust_level: pm_trust_level,
    methods: stubs!(0 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20 21 22 23 24 25 26 27 28 29
        30 31 32 33 34 35 36 37 38 39 40 41 42 43 44 45 46 47 48 49 50 51 52 53 54 55 56 57 58 59
        60 61 62 63),
};

type Method = unsafe extern "system" fn(*mut Iface) -> Hresult;
type Out = *mut *mut c_void;

/// The honest failure of a method with a known signature: NULL into its `[out, retval]`.
fn notimpl_out(i: usize, n: usize, out: Out) -> Hresult {
    if !out.is_null() {
        // SAFETY: the caller's out pointer, checked non-null (writable per the method contract).
        unsafe { *out = null_mut() };
    }
    trace!(
        "{} method {n} (vtable slot {}) -> E_NOTIMPL, out NULL",
        IIDS.get(i).map_or("?", |x| x.0),
        n + 6
    );
    E_NOTIMPL
}

// Typed stubs: K = the out pointer's position after `this`; earlier arguments are register- or
// stack-slot sized (HSTRING, interface pointers, 32-bit enums widened by the ABI), ignored.
unsafe extern "system" fn o1<const I: usize, const N: usize>(_t: *mut Iface, o: Out) -> Hresult {
    notimpl_out(I, N, o)
}
unsafe extern "system" fn o2<const I: usize, const N: usize>(
    _t: *mut Iface,
    _a: usize,
    o: Out,
) -> Hresult {
    notimpl_out(I, N, o)
}
unsafe extern "system" fn o3<const I: usize, const N: usize>(
    _t: *mut Iface,
    _a: usize,
    _b: usize,
    o: Out,
) -> Hresult {
    notimpl_out(I, N, o)
}
unsafe extern "system" fn o4<const I: usize, const N: usize>(
    _t: *mut Iface,
    _a: usize,
    _b: usize,
    _c: usize,
    o: Out,
) -> Hresult {
    notimpl_out(I, N, o)
}
unsafe extern "system" fn o5<const I: usize, const N: usize>(
    _t: *mut Iface,
    _a: usize,
    _b: usize,
    _c: usize,
    _d: usize,
    o: Out,
) -> Hresult {
    notimpl_out(I, N, o)
}

/// The typed stub for method N of interface I, if [`crate::out_arg`] knows its out position.
const fn typed<const I: usize, const N: usize>() -> Option<Method> {
    // SAFETY: (each arm) callers call the slot with the method's real signature (the table
    // only erases the type; the ARM64EC entry thunk is the real function's).
    unsafe {
        use core::mem::transmute as t;
        type F1 = unsafe extern "system" fn(*mut Iface, Out) -> Hresult;
        type F2 = unsafe extern "system" fn(*mut Iface, usize, Out) -> Hresult;
        type F3 = unsafe extern "system" fn(*mut Iface, usize, usize, Out) -> Hresult;
        type F4 = unsafe extern "system" fn(*mut Iface, usize, usize, usize, Out) -> Hresult;
        type F5 = unsafe extern "system" fn(*mut Iface, usize, usize, usize, usize, Out) -> Hresult;
        match crate::out_arg(I, N) {
            1 => Some(t::<F1, Method>(o1::<I, N>)),
            2 => Some(t::<F2, Method>(o2::<I, N>)),
            3 => Some(t::<F3, Method>(o3::<I, N>)),
            4 => Some(t::<F4, Method>(o4::<I, N>)),
            5 => Some(t::<F5, Method>(o5::<I, N>)),
            _ => None,
        }
    }
}

/// VTBL with the typed stubs of interface I for methods 0..16 (no IPackageManagerN declares more
/// than 16; [`crate::OUT_ARG`]'s rows are checked against that in the tests).
macro_rules! typed_vtbl {
    ($i:literal) => {{
        let mut m = VTBL.methods;
        typed_vtbl!(@set m $i; 0 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15);
        m
    }};
    (@set $m:ident $i:literal; $($n:literal)*) => {
        $( if let Some(f) = typed::<$i, $n>() { $m[$n] = f; } )*
    };
}

/// IPackageManager's own table: typed stubs, and the method whose argument checks Windows documents.
static VTBL_PM1: Vtbl = {
    let mut m = typed_vtbl!(0);
    let f =
        // SAFETY: callers call the slot with the method's real signature (the table only erases
        // the type; the ARM64EC entry thunk is the real function's).
        unsafe {
        core::mem::transmute::<
            unsafe extern "system" fn(
                *mut Iface,
                *mut c_void,
                *mut c_void,
                *mut *mut c_void,
            ) -> Hresult,
            Method,
        >(find_by_name_publisher)
    };
    m[crate::PM1_FIND_BY_NAME_PUBLISHER] = f;
    Vtbl { methods: m, ..VTBL }
};
static VTBL_PM2: Vtbl = Vtbl {
    methods: typed_vtbl!(1),
    ..VTBL
};
static VTBL_PM6: Vtbl = Vtbl {
    methods: typed_vtbl!(4),
    ..VTBL
};

/// The vtable of interface i.
fn vtbl_of(i: usize) -> &'static Vtbl {
    match i {
        0 => &VTBL_PM1,
        1 => &VTBL_PM2,
        4 => &VTBL_PM6,
        _ => &VTBL,
    }
}

/// IPackageManager::FindPackagesByNamePublisher: both strings are required (E_INVALIDARG);
/// with both, the honest E_NOTIMPL (there is no package repository to search).
unsafe extern "system" fn find_by_name_publisher(
    _this: *mut Iface,
    name: *mut c_void,
    publisher: *mut c_void,
    out: *mut *mut c_void,
) -> Hresult {
    if !out.is_null() {
        // SAFETY: checked non-null.
        unsafe { *out = null_mut() };
    }
    let hr =
        crate::find_by_name_publisher_hr(!name.is_null(), !publisher.is_null(), !out.is_null());
    trace!(
        "IPackageManager::FindPackagesByNamePublisher -> {:#x}",
        hr as u32
    );
    hr
}

fn new_package_manager() -> *mut Iface {
    let obj = Box::new(Obj {
        ifaces: core::array::from_fn(|i| Iface {
            vtbl: vtbl_of(i),
            obj: null_mut(),
            index: i,
        }),
        refs: AtomicU32::new(1),
    });
    let p = Box::into_raw(obj);
    // SAFETY: p is the live box; the back pointers are set before the object is shared.
    unsafe {
        for f in (*p).ifaces.iter_mut() {
            f.obj = p;
        }
        (&raw mut (*p).ifaces[0]).cast()
    }
}

unsafe extern "system" fn pm_qi(
    this: *mut Iface,
    iid: *const Guid,
    out: *mut *mut c_void,
) -> Hresult {
    if out.is_null() {
        return E_POINTER;
    }
    if iid.is_null() {
        // SAFETY: out checked non-null.
        unsafe { *out = null_mut() };
        return E_POINTER;
    }
    // SAFETY: `this` is ours; iid checked non-null.
    let (obj, iid) = unsafe { ((*this).obj.cast_mut(), *iid) };
    let idx = match qi(&iid) {
        Qi::Primary => 0,
        Qi::Iface(i) => i,
        Qi::No => {
            trace!("QueryInterface({iid:x?}) -> E_NOINTERFACE");
            // SAFETY: out checked non-null.
            unsafe { *out = null_mut() };
            return E_NOINTERFACE;
        }
    };
    // SAFETY: obj is live while the caller holds `this`; the interface is part of it.
    unsafe {
        (*obj).refs.fetch_add(1, Ordering::Relaxed);
        *out = (&raw mut (*obj).ifaces[idx]).cast();
    }
    S_OK
}

unsafe extern "system" fn pm_add_ref(this: *mut Iface) -> u32 {
    // SAFETY: `this` is ours and live.
    unsafe { (*(*this).obj).refs.fetch_add(1, Ordering::Relaxed) + 1 }
}

unsafe extern "system" fn pm_release(this: *mut Iface) -> u32 {
    // SAFETY: `this` is ours and live until the count reaches zero.
    let obj = unsafe { (*this).obj.cast_mut() };
    // SAFETY: as above.
    let n = unsafe { (*obj).refs.fetch_sub(1, Ordering::Release) } - 1;
    if n == 0 {
        std::sync::atomic::fence(Ordering::Acquire);
        // SAFETY: the last reference: the box from new_package_manager is freed once.
        drop(unsafe { Box::from_raw(obj) });
    }
    n
}

unsafe extern "system" fn pm_get_iids(
    _this: *mut Iface,
    n: *mut u32,
    out: *mut *mut Guid,
) -> Hresult {
    if n.is_null() || out.is_null() {
        return E_POINTER;
    }
    let Some(c) = combase() else {
        return E_OUTOFMEMORY;
    };
    // SAFETY: CoTaskMemAlloc of the array the caller frees with CoTaskMemFree.
    let p = unsafe { (c.task_alloc)(size_of::<Guid>() * IIDS.len()) }.cast::<Guid>();
    if p.is_null() {
        // SAFETY: n/out checked non-null.
        unsafe { (*n, *out) = (0, null_mut()) };
        return E_OUTOFMEMORY;
    }
    // SAFETY: p holds IIDS.len() GUIDs; n/out checked non-null.
    unsafe {
        for (i, (_, g)) in IIDS.iter().enumerate() {
            p.add(i).write_unaligned(*g);
        }
        (*n, *out) = (IIDS.len() as u32, p);
    }
    S_OK
}

fn class_name(out: *mut *mut c_void) -> Hresult {
    if out.is_null() {
        return E_POINTER;
    }
    let Some(c) = combase() else {
        return E_OUTOFMEMORY;
    };
    let w: Vec<u16> = CLASS_NAME.encode_utf16().collect();
    // SAFETY: w is w.len() UTF-16 units; out checked non-null.
    unsafe { (c.create_string)(w.as_ptr(), w.len() as u32, out.cast()) }
}

unsafe extern "system" fn pm_class_name(_this: *mut Iface, out: *mut *mut c_void) -> Hresult {
    class_name(out)
}

unsafe extern "system" fn pm_trust_level(_this: *mut Iface, out: *mut i32) -> Hresult {
    if out.is_null() {
        return E_POINTER;
    }
    // SAFETY: checked non-null. BaseTrust.
    unsafe { *out = 0 };
    S_OK
}

/// The activation factory: a static object (no count to keep).
#[repr(C)]
struct Factory {
    vtbl: *const FactoryVtbl,
}

// SAFETY: immutable static.
unsafe impl Sync for Factory {}

#[repr(C)]
struct FactoryVtbl {
    query_interface:
        unsafe extern "system" fn(*mut Factory, *const Guid, *mut *mut c_void) -> Hresult,
    add_ref: unsafe extern "system" fn(*mut Factory) -> u32,
    release: unsafe extern "system" fn(*mut Factory) -> u32,
    get_iids: unsafe extern "system" fn(*mut Factory, *mut u32, *mut *mut Guid) -> Hresult,
    get_runtime_class_name: unsafe extern "system" fn(*mut Factory, *mut *mut c_void) -> Hresult,
    get_trust_level: unsafe extern "system" fn(*mut Factory, *mut i32) -> Hresult,
    activate_instance: unsafe extern "system" fn(*mut Factory, *mut *mut c_void) -> Hresult,
}

static FACTORY_VTBL: FactoryVtbl = FactoryVtbl {
    query_interface: f_qi,
    add_ref: f_ref,
    release: f_ref,
    get_iids: f_get_iids,
    get_runtime_class_name: f_class_name,
    get_trust_level: f_trust_level,
    activate_instance: f_activate,
};

static FACTORY: Factory = Factory {
    vtbl: &FACTORY_VTBL,
};

unsafe extern "system" fn f_qi(
    this: *mut Factory,
    iid: *const Guid,
    out: *mut *mut c_void,
) -> Hresult {
    if out.is_null() {
        return E_POINTER;
    }
    let ok = !iid.is_null() && {
        // SAFETY: checked non-null.
        let g = unsafe { *iid };
        g == crate::IID_IUNKNOWN
            || g == crate::IID_IINSPECTABLE
            || g == crate::IID_IAGILEOBJECT
            || g == IID_IACTIVATIONFACTORY
    };
    // SAFETY: out checked non-null.
    unsafe { *out = if ok { this.cast() } else { null_mut() } };
    if ok { S_OK } else { E_NOINTERFACE }
}

unsafe extern "system" fn f_ref(_this: *mut Factory) -> u32 {
    1
}

unsafe extern "system" fn f_get_iids(
    _this: *mut Factory,
    n: *mut u32,
    out: *mut *mut Guid,
) -> Hresult {
    if n.is_null() || out.is_null() {
        return E_POINTER;
    }
    // SAFETY: checked non-null; an empty list needs no allocation.
    unsafe { (*n, *out) = (0, null_mut()) };
    S_OK
}

unsafe extern "system" fn f_class_name(_this: *mut Factory, out: *mut *mut c_void) -> Hresult {
    class_name(out)
}

unsafe extern "system" fn f_trust_level(_this: *mut Factory, out: *mut i32) -> Hresult {
    if out.is_null() {
        return E_POINTER;
    }
    // SAFETY: checked non-null.
    unsafe { *out = 0 };
    S_OK
}

unsafe extern "system" fn f_activate(_this: *mut Factory, out: *mut *mut c_void) -> Hresult {
    if out.is_null() {
        return E_POINTER;
    }
    trace!("PackageManager activated");
    // SAFETY: checked non-null; the new object's primary interface is IInspectable.
    unsafe { *out = new_package_manager().cast() };
    S_OK
}

/// DllGetActivationFactory: PackageManager here, other classes (and the i386 face) to Wine.
///
/// # Safety
/// `class` is an HSTRING or null; `out` is null or writable.
pub unsafe fn get_activation_factory(class: *mut c_void, out: *mut *mut c_void) -> Option<Hresult> {
    let c = combase()?;
    let mut n = 0u32;
    // SAFETY: class is an HSTRING (the caller's contract); null is the empty string.
    let p = unsafe { (c.raw_buffer)(class, &mut n) };
    let name: &[u16] = if p.is_null() {
        &[]
    } else {
        // SAFETY: n UTF-16 units at p, alive for this call.
        unsafe { std::slice::from_raw_parts(p, n as usize) }
    };
    if !serves(name) {
        return None;
    }
    if out.is_null() {
        return Some(E_POINTER);
    }
    trace!("DllGetActivationFactory({CLASS_NAME})");
    // SAFETY: checked non-null; the factory is static.
    unsafe { *out = (&raw const FACTORY).cast_mut().cast() };
    Some(S_OK)
}

/// Objects of this DLL may be alive: never unload.
pub unsafe fn can_unload_now() -> Option<Hresult> {
    Some(S_FALSE)
}

//! The Windows side: the activation factory and its voice list, the synthesizer, its options
//! and the voice, and the exports; their tests under Wine. Every object is agile
//! (`marshaling_behavior(agile)` in the SDK metadata, so IAgileObject is answered): the factory,
//! the voice and the voice list are immutable statics (their counts are nominal), a synthesizer
//! and its options are counted heap objects whose state is atomics or one mutex, under which no
//! app code runs. Synthesis is forwarded to a synthesizer of Wine's own windows.media.speech.dll
//! (one per synthesizer of ours, made on first use), so an app that speaks does as well as on Wine.
//!
//! Object layout: `[vtable; N]` first, one per interface slot; an interface pointer is the
//! address of its slot, so a method of slot `S` finds its object `S` words before `this`.
//! Slot 0 also answers IUnknown, IInspectable and IAgileObject.

use crate::{
    CLASS, CLASS_E_CLASSNOTAVAILABLE, E_FAIL, E_INVALIDARG, E_NOINTERFACE, E_NOTIMPL,
    E_OUTOFMEMORY, E_POINTER, Guid, Hresult, IID_IACTIVATIONFACTORY, IID_IAGILEOBJECT,
    IID_ICLOSABLE, IID_IINSPECTABLE, IID_IINSTALLEDVOICESSTATIC, IID_ISPEECHSYNTHESIZER,
    IID_ISPEECHSYNTHESIZER2, IID_ISPEECHSYNTHESIZEROPTIONS, IID_ISPEECHSYNTHESIZEROPTIONS2,
    IID_ISPEECHSYNTHESIZEROPTIONS3, IID_IUNKNOWN, IID_IVECTORVIEW_VOICEINFORMATION,
    IID_IVOICEINFORMATION, OPTIONS_CLASS, Options, RO_E_CLOSED, S_FALSE, S_OK, VECTOR_CLASS,
    VOICE_CLASS, Voice, accepts_voice, check_index, many, voice, wine_dll_path,
};
use std::ffi::c_void;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering, fence};
use std::sync::{Mutex, MutexGuard, OnceLock};

type Hstring = *mut c_void;
type This = *mut c_void;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn LoadLibraryW(name: *const u16) -> *mut c_void;
    fn LoadLibraryExW(name: *const u16, file: *mut c_void, flags: u32) -> *mut c_void;
    fn GetProcAddress(m: *mut c_void, name: *const u8) -> *mut c_void;
    fn GetUserDefaultLocaleName(name: *mut u16, len: i32) -> i32;
}

#[link(name = "advapi32")]
unsafe extern "system" {
    fn RegGetValueW(
        key: *mut c_void,
        sub: *const u16,
        value: *const u16,
        flags: u32,
        ty: *mut u32,
        data: *mut c_void,
        len: *mut u32,
    ) -> i32;
}

const HKEY_LOCAL_MACHINE: *mut c_void = 0x8000_0002_u32 as i32 as isize as *mut c_void;
/// REG_SZ, and REG_EXPAND_SZ expanded (RegGetValueW refuses RRF_RT_REG_EXPAND_SZ without RRF_NOEXPAND).
const RRF_RT_REG_SZ: u32 = 0x2;
const LOAD_LIBRARY_SEARCH_SYSTEM32: u32 = 0x800;

#[link(name = "ole32")]
unsafe extern "system" {
    fn CoTaskMemAlloc(size: usize) -> *mut c_void;
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

// ---------------------------------------------------------------------------------------
// HSTRINGs (combase's, loaded on first use: combase is in every process that reached here)

type CreateString = unsafe extern "system" fn(*const u16, u32, *mut Hstring) -> Hresult;
type DeleteString = unsafe extern "system" fn(Hstring) -> Hresult;
type RawBuffer = unsafe extern "system" fn(Hstring, *mut u32) -> *const u16;

struct Strings {
    create: CreateString,
    delete: DeleteString,
    raw: RawBuffer,
}

fn strings() -> Option<&'static Strings> {
    static S: OnceLock<Option<Strings>> = OnceLock::new();
    S.get_or_init(|| {
        let name: Vec<u16> = "combase.dll\0".encode_utf16().collect();
        // SAFETY: a NUL-terminated name; the module stays loaded.
        let m = unsafe { LoadLibraryW(name.as_ptr()) };
        if m.is_null() {
            return None;
        }
        let get = |n: &std::ffi::CStr| {
            // SAFETY: a loaded module and a NUL-terminated name.
            let p = unsafe { GetProcAddress(m, n.as_ptr().cast()) };
            (!p.is_null()).then_some(p)
        };
        let (c, d, r) = (
            get(c"WindowsCreateString")?,
            get(c"WindowsDeleteString")?,
            get(c"WindowsGetStringRawBuffer")?,
        );
        // SAFETY: each is combase's export of the documented signature.
        unsafe {
            Some(Strings {
                create: std::mem::transmute::<*mut c_void, CreateString>(c),
                delete: std::mem::transmute::<*mut c_void, DeleteString>(d),
                raw: std::mem::transmute::<*mut c_void, RawBuffer>(r),
            })
        }
    })
    .as_ref()
}

/// A new HSTRING of `s` into `*out` (empty: the null HSTRING).
///
/// # Safety
/// `out` is null or writable.
unsafe fn hstring(s: &str, out: *mut Hstring) -> Hresult {
    if out.is_null() {
        return E_POINTER;
    }
    // SAFETY: checked non-null.
    unsafe { *out = null_mut() };
    if s.is_empty() {
        return S_OK;
    }
    let Some(c) = strings() else {
        return E_FAIL;
    };
    let w: Vec<u16> = s.encode_utf16().collect();
    // SAFETY: w is valid for its length; out is writable.
    unsafe { (c.create)(w.as_ptr(), w.len() as u32, out) }
}

/// The text of an HSTRING (the null HSTRING is empty).
///
/// # Safety
/// `h` is null or a live HSTRING.
unsafe fn text(h: Hstring) -> Option<String> {
    if h.is_null() {
        return Some(String::new());
    }
    let c = strings()?;
    let mut n = 0u32;
    // SAFETY: a live HSTRING (the caller's contract); n is writable.
    let p = unsafe { (c.raw)(h, &mut n) };
    if p.is_null() {
        return Some(String::new());
    }
    // SAFETY: the HSTRING's buffer holds n units while it lives.
    String::from_utf16(unsafe { std::slice::from_raw_parts(p, n as usize) }).ok()
}

// ---------------------------------------------------------------------------------------
// IUnknown and IInspectable, shared by every object

#[repr(C)]
struct InspVtbl {
    qi: unsafe extern "system" fn(This, *const Guid, *mut This) -> Hresult,
    add_ref: unsafe extern "system" fn(This) -> u32,
    release: unsafe extern "system" fn(This) -> u32,
    get_iids: unsafe extern "system" fn(This, *mut u32, *mut *mut Guid) -> Hresult,
    get_runtime_class_name: unsafe extern "system" fn(This, *mut Hstring) -> Hresult,
    get_trust_level: unsafe extern "system" fn(This, *mut i32) -> Hresult,
}

trait Class: Sized + 'static {
    /// The runtime class name (GetRuntimeClassName).
    const NAME: &'static str;
    /// The interface of each slot (GetIids; slot 0 is the default interface).
    const IIDS: &'static [Guid];
    fn add_ref(&self) -> u32;
    /// # Safety
    /// `this` holds a reference, given back here.
    unsafe fn release(this: *const Self) -> u32;
}

/// The object behind slot `S`'s interface pointer.
///
/// # Safety
/// `this` is slot `S` of a live `T`.
unsafe fn base<'a, T: Class, const S: usize>(this: This) -> &'a T {
    // SAFETY: the caller's contract: slot S is S pointers into the object.
    unsafe { &*(this as *const *const c_void).sub(S).cast::<T>() }
}

/// Slot `s`'s interface pointer of `t`.
fn slot<T: Class>(t: &T, s: usize) -> This {
    // SAFETY: every Class is #[repr(C)] with its slots' vtable array first.
    unsafe { (t as *const T as *mut *const c_void).add(s).cast() }
}

/// Slot 0 with a new reference (the default interface, IInspectable).
fn out_ref<T: Class>(t: &T, out: *mut This) -> Hresult {
    if out.is_null() {
        return E_POINTER;
    }
    t.add_ref();
    // SAFETY: checked non-null.
    unsafe { *out = slot(t, 0) };
    S_OK
}

unsafe extern "system" fn qi<T: Class, const S: usize>(
    this: This,
    iid: *const Guid,
    out: *mut This,
) -> Hresult {
    if out.is_null() {
        return E_POINTER;
    }
    // SAFETY: checked non-null.
    unsafe { *out = null_mut() };
    if iid.is_null() {
        return E_POINTER;
    }
    // SAFETY: checked non-null; this is slot S of a live T.
    let (iid, t) = unsafe { (*iid, base::<T, S>(this)) };
    let s = if [IID_IUNKNOWN, IID_IINSPECTABLE, IID_IAGILEOBJECT].contains(&iid) {
        0
    } else if let Some(s) = T::IIDS.iter().position(|i| *i == iid) {
        s
    } else {
        return E_NOINTERFACE;
    };
    t.add_ref();
    // SAFETY: checked non-null.
    unsafe { *out = slot(t, s) };
    S_OK
}

unsafe extern "system" fn add_ref<T: Class, const S: usize>(this: This) -> u32 {
    // SAFETY: slot S of a live T.
    unsafe { base::<T, S>(this) }.add_ref()
}

unsafe extern "system" fn release<T: Class, const S: usize>(this: This) -> u32 {
    // SAFETY: slot S of a live T whose reference the caller gives back.
    unsafe { T::release(base::<T, S>(this)) }
}

unsafe extern "system" fn get_iids<T: Class, const S: usize>(
    _this: This,
    count: *mut u32,
    iids: *mut *mut Guid,
) -> Hresult {
    if count.is_null() || iids.is_null() {
        return E_POINTER;
    }
    let n = T::IIDS.len();
    // SAFETY: CoTaskMemAlloc has no preconditions.
    let p = unsafe { CoTaskMemAlloc(size_of_val(T::IIDS)) }.cast::<Guid>();
    if p.is_null() {
        return E_OUTOFMEMORY;
    }
    // SAFETY: p has room for n GUIDs; both out pointers checked non-null.
    unsafe {
        std::ptr::copy_nonoverlapping(T::IIDS.as_ptr(), p, n);
        *count = n as u32;
        *iids = p;
    }
    S_OK
}

unsafe extern "system" fn get_runtime_class_name<T: Class, const S: usize>(
    _this: This,
    out: *mut Hstring,
) -> Hresult {
    // SAFETY: the caller's out pointer (null refused).
    unsafe { hstring(T::NAME, out) }
}

unsafe extern "system" fn get_trust_level<T: Class, const S: usize>(
    _this: This,
    out: *mut i32,
) -> Hresult {
    if out.is_null() {
        return E_POINTER;
    }
    // SAFETY: checked non-null; BaseTrust.
    unsafe { *out = 0 };
    S_OK
}

const fn insp<T: Class, const S: usize>() -> InspVtbl {
    InspVtbl {
        qi: qi::<T, S>,
        add_ref: add_ref::<T, S>,
        release: release::<T, S>,
        get_iids: get_iids::<T, S>,
        get_runtime_class_name: get_runtime_class_name::<T, S>,
        get_trust_level: get_trust_level::<T, S>,
    }
}

/// A static object's vtable pointer.
const fn vt<V>(v: &'static V) -> *const c_void {
    v as *const V as *const c_void
}

// ---------------------------------------------------------------------------------------
// The voice (static)

#[repr(C)]
struct VoiceObj {
    vt: [*const c_void; 1],
}

// SAFETY: immutable after construction; the vtable is a static.
unsafe impl Sync for VoiceObj {}

impl Class for VoiceObj {
    const NAME: &'static str = VOICE_CLASS;
    const IIDS: &'static [Guid] = &[IID_IVOICEINFORMATION];
    fn add_ref(&self) -> u32 {
        2
    }
    unsafe fn release(_: *const Self) -> u32 {
        1
    }
}

#[repr(C)]
struct VoiceVtbl {
    base: InspVtbl,
    display_name: unsafe extern "system" fn(This, *mut Hstring) -> Hresult,
    id: unsafe extern "system" fn(This, *mut Hstring) -> Hresult,
    language: unsafe extern "system" fn(This, *mut Hstring) -> Hresult,
    description: unsafe extern "system" fn(This, *mut Hstring) -> Hresult,
    gender: unsafe extern "system" fn(This, *mut i32) -> Hresult,
}

/// A VoiceInformation string getter.
macro_rules! voice_string {
    ($name:ident, $field:ident) => {
        unsafe extern "system" fn $name(_this: This, out: *mut Hstring) -> Hresult {
            // SAFETY: the caller's out pointer (null refused).
            unsafe { hstring(&info().$field, out) }
        }
    };
}

voice_string!(voice_display_name, display_name);
voice_string!(voice_id_string, id);
voice_string!(voice_language, language);
voice_string!(voice_description, description);

unsafe extern "system" fn voice_gender(_this: This, out: *mut i32) -> Hresult {
    if out.is_null() {
        return E_POINTER;
    }
    // SAFETY: checked non-null.
    unsafe { *out = info().gender };
    S_OK
}

static VOICE_VTBL: VoiceVtbl = VoiceVtbl {
    base: insp::<VoiceObj, 0>(),
    display_name: voice_display_name,
    id: voice_id_string,
    language: voice_language,
    description: voice_description,
    gender: voice_gender,
};

static VOICE: VoiceObj = VoiceObj {
    vt: [vt(&VOICE_VTBL)],
};

/// The voice's fields, in the user's language (read once per process).
fn info() -> &'static Voice {
    static V: OnceLock<Voice> = OnceLock::new();
    V.get_or_init(|| {
        let mut buf = [0u16; 85];
        // SAFETY: buf holds LOCALE_NAME_MAX_LENGTH units.
        let n = unsafe { GetUserDefaultLocaleName(buf.as_mut_ptr(), buf.len() as i32) };
        let name = (n > 1).then(|| String::from_utf16_lossy(&buf[..n as usize - 1]));
        voice(name.as_deref())
    })
}

// ---------------------------------------------------------------------------------------
// The voice list: IVectorView<VoiceInformation> of the one voice (static)

#[repr(C)]
struct VectorObj {
    vt: [*const c_void; 1],
}

// SAFETY: immutable; the vtable is a static.
unsafe impl Sync for VectorObj {}

impl Class for VectorObj {
    const NAME: &'static str = VECTOR_CLASS;
    const IIDS: &'static [Guid] = &[IID_IVECTORVIEW_VOICEINFORMATION];
    fn add_ref(&self) -> u32 {
        2
    }
    unsafe fn release(_: *const Self) -> u32 {
        1
    }
}

#[repr(C)]
struct VectorVtbl {
    base: InspVtbl,
    get_at: unsafe extern "system" fn(This, u32, *mut This) -> Hresult,
    size: unsafe extern "system" fn(This, *mut u32) -> Hresult,
    index_of: unsafe extern "system" fn(This, This, *mut u32, *mut u8) -> Hresult,
    get_many: unsafe extern "system" fn(This, u32, u32, *mut This, *mut u32) -> Hresult,
}

const VOICES: u32 = 1;

unsafe extern "system" fn vector_get_at(_this: This, i: u32, out: *mut This) -> Hresult {
    if out.is_null() {
        return E_POINTER;
    }
    // SAFETY: checked non-null.
    unsafe { *out = null_mut() };
    match check_index(i, VOICES) {
        Ok(()) => out_ref(&VOICE, out),
        Err(hr) => hr,
    }
}

unsafe extern "system" fn vector_size(_this: This, out: *mut u32) -> Hresult {
    if out.is_null() {
        return E_POINTER;
    }
    // SAFETY: checked non-null.
    unsafe { *out = VOICES };
    S_OK
}

unsafe extern "system" fn vector_index_of(
    _this: This,
    v: This,
    index: *mut u32,
    found: *mut u8,
) -> Hresult {
    if index.is_null() || found.is_null() {
        return E_POINTER;
    }
    // SAFETY: both checked non-null.
    unsafe {
        *index = 0;
        *found = u8::from(!v.is_null() && v == slot(&VOICE, 0));
    }
    S_OK
}

unsafe extern "system" fn vector_get_many(
    _this: This,
    start: u32,
    capacity: u32,
    items: *mut This,
    actual: *mut u32,
) -> Hresult {
    if actual.is_null() || (capacity > 0 && items.is_null()) {
        return E_POINTER;
    }
    // SAFETY: checked non-null.
    unsafe { *actual = 0 };
    let n = match many(start, capacity, VOICES) {
        Ok(n) => n,
        Err(hr) => return hr,
    };
    for k in 0..n as usize {
        // SAFETY: items has room for capacity >= n pointers (the method's contract).
        out_ref(&VOICE, unsafe { items.add(k) });
    }
    // SAFETY: checked non-null.
    unsafe { *actual = n };
    S_OK
}

static VECTOR_VTBL: VectorVtbl = VectorVtbl {
    base: insp::<VectorObj, 0>(),
    get_at: vector_get_at,
    size: vector_size,
    index_of: vector_index_of,
    get_many: vector_get_many,
};

static VECTOR: VectorObj = VectorObj {
    vt: [vt(&VECTOR_VTBL)],
};

// ---------------------------------------------------------------------------------------
// Wine's synthesizer, which synthesis is forwarded to

/// The Wine `DllPath` winclasses.rs saved beside ours (`VmmateWineDllPath`), from this
/// process's registry view.
fn saved_wine_dll() -> Option<String> {
    let wide = |s: &str| s.encode_utf16().chain([0]).collect::<Vec<u16>>();
    let key = wide(
        "Software\\Microsoft\\WindowsRuntime\\ActivatableClassId\\Windows.Media.SpeechSynthesis.SpeechSynthesizer",
    );
    let value = wide("VmmateWineDllPath");
    let mut buf = [0u16; 520];
    let mut len = size_of_val(&buf) as u32;
    // SAFETY: NUL-terminated names; buf holds len bytes; the type is not asked for.
    let rc = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            key.as_ptr(),
            value.as_ptr(),
            RRF_RT_REG_SZ,
            null_mut(),
            buf.as_mut_ptr().cast(),
            &mut len,
        )
    };
    if rc != 0 {
        return None;
    }
    let got = &buf[..(len as usize / 2).min(buf.len())];
    let end = got.iter().position(|&c| c == 0).unwrap_or(got.len());
    Some(String::from_utf16_lossy(&got[..end]))
}

/// Wine's activation factory of the class (one reference, kept for the process), or None when
/// its DLL or the class is not there.
fn wine_factory() -> Option<This> {
    static F: OnceLock<Option<usize>> = OnceLock::new();
    let f = F.get_or_init(|| {
        let saved = saved_wine_dll();
        let path = wine_dll_path(saved.as_deref());
        let flags = if path.contains(['\\', '/']) {
            0
        } else {
            LOAD_LIBRARY_SEARCH_SYSTEM32
        };
        let w: Vec<u16> = path.encode_utf16().chain([0]).collect();
        // SAFETY: a NUL-terminated name; the module stays loaded for the process.
        let m = unsafe { LoadLibraryExW(w.as_ptr(), null_mut(), flags) };
        if m.is_null() {
            return None;
        }
        // SAFETY: a loaded module and a NUL-terminated name.
        let p = unsafe { GetProcAddress(m, c"DllGetActivationFactory".as_ptr().cast()) };
        if p.is_null()
            || std::ptr::eq(
                p.cast_const().cast::<()>(),
                DllGetActivationFactory as *const (),
            )
        {
            return None;
        }
        // SAFETY: the export's documented signature.
        let get = unsafe {
            std::mem::transmute::<
                *mut c_void,
                unsafe extern "system" fn(Hstring, *mut This) -> Hresult,
            >(p)
        };
        let mut class = null_mut();
        // SAFETY: class is writable.
        if unsafe { hstring(CLASS, &mut class) } < 0 {
            return None;
        }
        let mut f = null_mut();
        // SAFETY: a live HSTRING and a writable out pointer.
        let hr = unsafe { get(class, &mut f) };
        if let Some(s) = strings() {
            // SAFETY: our reference to class, given back.
            unsafe { (s.delete)(class) };
        }
        (hr >= 0 && !f.is_null()).then_some(f as usize)
    });
    f.map(|f| f as This)
}

/// A new Wine ISpeechSynthesizer (one reference), or null.
fn new_wine_synth() -> This {
    let Some(f) = wine_factory() else {
        return null_mut();
    };
    let mut i = null_mut();
    // SAFETY: Wine's IActivationFactory (kept alive by wine_factory); i is writable.
    let hr = unsafe { ((**(f as *mut *const ActivationVtbl)).activate_instance)(f, &mut i) };
    if hr < 0 || i.is_null() {
        return null_mut();
    }
    // SAFETY: i is the IInspectable Wine just returned; its reference is given back after the QI.
    unsafe {
        let v = &**(i as *mut *const InspVtbl);
        let mut s = null_mut();
        let hr = (v.qi)(i, &IID_ISPEECHSYNTHESIZER, &mut s);
        (v.release)(i);
        if hr < 0 { null_mut() } else { s }
    }
}

// ---------------------------------------------------------------------------------------
// The synthesizer's options (one per synthesizer)

#[repr(C)]
struct OptionsObj {
    vt: [*const c_void; 3],
    refs: AtomicU32,
    state: Mutex<Options>,
}

impl Class for OptionsObj {
    const NAME: &'static str = OPTIONS_CLASS;
    const IIDS: &'static [Guid] = &[
        IID_ISPEECHSYNTHESIZEROPTIONS,
        IID_ISPEECHSYNTHESIZEROPTIONS2,
        IID_ISPEECHSYNTHESIZEROPTIONS3,
    ];
    fn add_ref(&self) -> u32 {
        self.refs.fetch_add(1, Ordering::Relaxed) + 1
    }
    unsafe fn release(this: *const Self) -> u32 {
        // SAFETY: the caller's reference.
        let n = unsafe { &*this }.refs.fetch_sub(1, Ordering::Release) - 1;
        if n == 0 {
            fence(Ordering::Acquire);
            // SAFETY: the last reference to the Box.
            drop(unsafe { Box::from_raw(this.cast_mut()) });
        }
        n
    }
}

#[repr(C)]
struct Options1Vtbl {
    base: InspVtbl,
    word: unsafe extern "system" fn(This, *mut u8) -> Hresult,
    set_word: unsafe extern "system" fn(This, u8) -> Hresult,
    sentence: unsafe extern "system" fn(This, *mut u8) -> Hresult,
    set_sentence: unsafe extern "system" fn(This, u8) -> Hresult,
}

#[repr(C)]
struct Options2Vtbl {
    base: InspVtbl,
    volume: unsafe extern "system" fn(This, *mut f64) -> Hresult,
    set_volume: unsafe extern "system" fn(This, f64) -> Hresult,
    rate: unsafe extern "system" fn(This, *mut f64) -> Hresult,
    set_rate: unsafe extern "system" fn(This, f64) -> Hresult,
    pitch: unsafe extern "system" fn(This, *mut f64) -> Hresult,
    set_pitch: unsafe extern "system" fn(This, f64) -> Hresult,
}

#[repr(C)]
struct Options3Vtbl {
    base: InspVtbl,
    appended: unsafe extern "system" fn(This, *mut i32) -> Hresult,
    set_appended: unsafe extern "system" fn(This, i32) -> Hresult,
    punctuation: unsafe extern "system" fn(This, *mut i32) -> Hresult,
    set_punctuation: unsafe extern "system" fn(This, i32) -> Hresult,
}

/// A getter of slot `S`: `f` of the options into `*out`.
///
/// # Safety
/// `this` is slot `S` of a live options object; `out` is null or writable.
unsafe fn get<const S: usize, V>(
    this: This,
    out: *mut V,
    f: impl FnOnce(&Options) -> V,
) -> Hresult {
    if out.is_null() {
        return E_POINTER;
    }
    // SAFETY: the caller's contract.
    let o = unsafe { base::<OptionsObj, S>(this) };
    let v = f(&lock(&o.state));
    // SAFETY: checked non-null.
    unsafe { out.write(v) };
    S_OK
}

/// A setter of slot `S`.
///
/// # Safety
/// `this` is slot `S` of a live options object.
unsafe fn set<const S: usize>(
    this: This,
    f: impl FnOnce(&mut Options) -> Result<(), Hresult>,
) -> Hresult {
    // SAFETY: the caller's contract.
    let o = unsafe { base::<OptionsObj, S>(this) };
    f(&mut lock(&o.state)).err().unwrap_or(S_OK)
}

/// An options getter: the value the expression reads from the options.
macro_rules! getter {
    ($name:ident, $slot:literal, $ty:ty, |$o:ident| $e:expr) => {
        unsafe extern "system" fn $name(this: This, out: *mut $ty) -> Hresult {
            // SAFETY: slot $slot of a live options object, by the vtable it is called through.
            unsafe { get::<$slot, _>(this, out, |$o| $e) }
        }
    };
}

/// An options setter: the expression's check and store.
macro_rules! setter {
    ($name:ident, $slot:literal, $ty:ty, |$o:ident, $v:ident| $e:expr) => {
        unsafe extern "system" fn $name(this: This, $v: $ty) -> Hresult {
            // SAFETY: slot $slot of a live options object, by the vtable it is called through.
            unsafe { set::<$slot>(this, |$o| $e) }
        }
    };
}

getter!(opt_word, 0, u8, |o| u8::from(o.word_boundaries));
setter!(opt_set_word, 0, u8, |o, v| {
    o.word_boundaries = v != 0;
    Ok(())
});
getter!(opt_sentence, 0, u8, |o| u8::from(o.sentence_boundaries));
setter!(opt_set_sentence, 0, u8, |o, v| {
    o.sentence_boundaries = v != 0;
    Ok(())
});
getter!(opt_volume, 1, f64, |o| o.volume);
setter!(opt_set_volume, 1, f64, |o, v| o.set_volume(v));
getter!(opt_rate, 1, f64, |o| o.rate);
setter!(opt_set_rate, 1, f64, |o, v| o.set_rate(v));
getter!(opt_pitch, 1, f64, |o| o.pitch);
setter!(opt_set_pitch, 1, f64, |o, v| o.set_pitch(v));
getter!(opt_appended, 2, i32, |o| o.appended_silence);
setter!(opt_set_appended, 2, i32, |o, v| o.set_appended_silence(v));
getter!(opt_punctuation, 2, i32, |o| o.punctuation_silence);
setter!(opt_set_punctuation, 2, i32, |o, v| o
    .set_punctuation_silence(v));

static OPTIONS1_VTBL: Options1Vtbl = Options1Vtbl {
    base: insp::<OptionsObj, 0>(),
    word: opt_word,
    set_word: opt_set_word,
    sentence: opt_sentence,
    set_sentence: opt_set_sentence,
};

static OPTIONS2_VTBL: Options2Vtbl = Options2Vtbl {
    base: insp::<OptionsObj, 1>(),
    volume: opt_volume,
    set_volume: opt_set_volume,
    rate: opt_rate,
    set_rate: opt_set_rate,
    pitch: opt_pitch,
    set_pitch: opt_set_pitch,
};

static OPTIONS3_VTBL: Options3Vtbl = Options3Vtbl {
    base: insp::<OptionsObj, 2>(),
    appended: opt_appended,
    set_appended: opt_set_appended,
    punctuation: opt_punctuation,
    set_punctuation: opt_set_punctuation,
};

// ---------------------------------------------------------------------------------------
// The synthesizer

#[repr(C)]
struct SynthObj {
    vt: [*const c_void; 3],
    refs: AtomicU32,
    closed: AtomicBool,
    /// One reference to this synthesizer's options (its slot 0).
    options: This,
    /// One reference to Wine's synthesizer that synthesis goes to (0: none), made on first use.
    wine: OnceLock<usize>,
}

impl Class for SynthObj {
    const NAME: &'static str = CLASS;
    const IIDS: &'static [Guid] = &[
        IID_ISPEECHSYNTHESIZER,
        IID_ISPEECHSYNTHESIZER2,
        IID_ICLOSABLE,
    ];
    fn add_ref(&self) -> u32 {
        self.refs.fetch_add(1, Ordering::Relaxed) + 1
    }
    unsafe fn release(this: *const Self) -> u32 {
        // SAFETY: the caller's reference.
        let n = unsafe { &*this }.refs.fetch_sub(1, Ordering::Release) - 1;
        if n == 0 {
            fence(Ordering::Acquire);
            // SAFETY: the last reference to the Box; it held one reference to its options and
            // one to Wine's synthesizer, if it made one.
            unsafe {
                let b = Box::from_raw(this.cast_mut());
                (OPTIONS1_VTBL.base.release)(b.options);
                if let Some(&w) = b.wine.get()
                    && w != 0
                {
                    let w = w as This;
                    ((**(w as *mut *const InspVtbl)).release)(w);
                }
            }
        }
        n
    }
}

#[repr(C)]
struct Synth1Vtbl {
    base: InspVtbl,
    text_to_stream: unsafe extern "system" fn(This, Hstring, *mut This) -> Hresult,
    ssml_to_stream: unsafe extern "system" fn(This, Hstring, *mut This) -> Hresult,
    set_voice: unsafe extern "system" fn(This, This) -> Hresult,
    voice: unsafe extern "system" fn(This, *mut This) -> Hresult,
}

#[repr(C)]
struct Synth2Vtbl {
    base: InspVtbl,
    options: unsafe extern "system" fn(This, *mut This) -> Hresult,
}

#[repr(C)]
struct ClosableVtbl {
    base: InspVtbl,
    close: unsafe extern "system" fn(This) -> Hresult,
}

/// # Safety
/// `this` is slot `S` of a live synthesizer.
unsafe fn open<'a, const S: usize>(this: This) -> Result<&'a SynthObj, Hresult> {
    // SAFETY: the caller's contract.
    let s = unsafe { base::<SynthObj, S>(this) };
    if s.closed.load(Ordering::Acquire) {
        Err(RO_E_CLOSED)
    } else {
        Ok(s)
    }
}

/// Synthesize{Text,Ssml}ToStreamAsync: Wine's synthesizer's (E_NOTIMPL without one; a voice that
/// speaks through the Mac is a follow-up).
///
/// # Safety
/// `this` is slot 0 of a live synthesizer; `text` a live HSTRING or null; `out` null or writable.
unsafe fn synthesize(this: This, text: Hstring, out: *mut This, ssml: bool) -> Hresult {
    if out.is_null() {
        return E_POINTER;
    }
    // SAFETY: checked non-null.
    unsafe { *out = null_mut() };
    // SAFETY: the caller's contract.
    let s = match unsafe { open::<0>(this) } {
        Ok(s) => s,
        Err(hr) => return hr,
    };
    let w = *s.wine.get_or_init(|| new_wine_synth() as usize) as This;
    if w.is_null() {
        return E_NOTIMPL;
    }
    // SAFETY: Wine's ISpeechSynthesizer, alive while this synthesizer is; the app's arguments.
    unsafe {
        let v = &**(w as *mut *const Synth1Vtbl);
        if ssml {
            (v.ssml_to_stream)(w, text, out)
        } else {
            (v.text_to_stream)(w, text, out)
        }
    }
}

unsafe extern "system" fn synthesize_text(this: This, text: Hstring, out: *mut This) -> Hresult {
    // SAFETY: slot 0 of a live synthesizer, by the vtable it is called through.
    unsafe { synthesize(this, text, out, false) }
}

unsafe extern "system" fn synthesize_ssml(this: This, ssml: Hstring, out: *mut This) -> Hresult {
    // SAFETY: as synthesize_text.
    unsafe { synthesize(this, ssml, out, true) }
}

/// The id of a VoiceInformation the app passes (ours, or one from elsewhere).
///
/// # Safety
/// `v` is a live IVoiceInformation.
unsafe fn voice_id(v: This) -> Option<String> {
    if v == slot(&VOICE, 0) {
        return Some(info().id.clone());
    }
    // SAFETY: an IVoiceInformation pointer (the caller's contract): its vtable is VoiceVtbl's layout.
    let vt = unsafe { &**(v as *mut *const VoiceVtbl) };
    let mut h = null_mut();
    // SAFETY: the voice's own getter; h is writable.
    if unsafe { (vt.id)(v, &mut h) } < 0 {
        return None;
    }
    // SAFETY: h is the HSTRING just returned (or null).
    let id = unsafe { text(h) };
    if !h.is_null()
        && let Some(s) = strings()
    {
        // SAFETY: our reference to h, given back.
        unsafe { (s.delete)(h) };
    }
    id
}

unsafe extern "system" fn synth_set_voice(this: This, v: This) -> Hresult {
    // SAFETY: slot 0 of a live synthesizer.
    if let Err(hr) = unsafe { open::<0>(this) } {
        return hr;
    }
    // SAFETY: a non-null VoiceInformation of the app (the method's contract).
    if v.is_null() || !unsafe { voice_id(v) }.is_some_and(|id| accepts_voice(&id)) {
        return E_INVALIDARG;
    }
    S_OK
}

unsafe extern "system" fn synth_voice(this: This, out: *mut This) -> Hresult {
    if out.is_null() {
        return E_POINTER;
    }
    // SAFETY: checked non-null.
    unsafe { *out = null_mut() };
    // SAFETY: slot 0 of a live synthesizer.
    match unsafe { open::<0>(this) } {
        Ok(_) => out_ref(&VOICE, out),
        Err(hr) => hr,
    }
}

unsafe extern "system" fn synth_options(this: This, out: *mut This) -> Hresult {
    if out.is_null() {
        return E_POINTER;
    }
    // SAFETY: checked non-null.
    unsafe { *out = null_mut() };
    // SAFETY: slot 1 of a live synthesizer.
    match unsafe { open::<1>(this) } {
        Ok(s) => {
            // SAFETY: the synthesizer's reference keeps its options alive.
            let o = unsafe { base::<OptionsObj, 0>(s.options) };
            out_ref(o, out)
        }
        Err(hr) => hr,
    }
}

unsafe extern "system" fn synth_close(this: This) -> Hresult {
    // SAFETY: slot 2 of a live synthesizer.
    unsafe { base::<SynthObj, 2>(this) }
        .closed
        .store(true, Ordering::Release);
    S_OK
}

static SYNTH1_VTBL: Synth1Vtbl = Synth1Vtbl {
    base: insp::<SynthObj, 0>(),
    text_to_stream: synthesize_text,
    ssml_to_stream: synthesize_ssml,
    set_voice: synth_set_voice,
    voice: synth_voice,
};

static SYNTH2_VTBL: Synth2Vtbl = Synth2Vtbl {
    base: insp::<SynthObj, 1>(),
    options: synth_options,
};

static CLOSABLE_VTBL: ClosableVtbl = ClosableVtbl {
    base: insp::<SynthObj, 2>(),
    close: synth_close,
};

/// A new synthesizer (one reference: its slot 0).
fn new_synth() -> This {
    let o = Box::leak(Box::new(OptionsObj {
        vt: [vt(&OPTIONS1_VTBL), vt(&OPTIONS2_VTBL), vt(&OPTIONS3_VTBL)],
        refs: AtomicU32::new(1),
        state: Mutex::new(Options::default()),
    }));
    let s = Box::leak(Box::new(SynthObj {
        vt: [vt(&SYNTH1_VTBL), vt(&SYNTH2_VTBL), vt(&CLOSABLE_VTBL)],
        refs: AtomicU32::new(1),
        closed: AtomicBool::new(false),
        options: slot(o, 0),
        wine: OnceLock::new(),
    }));
    slot(s, 0)
}

// ---------------------------------------------------------------------------------------
// The activation factory (static): IActivationFactory and IInstalledVoicesStatic

#[repr(C)]
struct FactoryObj {
    vt: [*const c_void; 2],
}

// SAFETY: immutable; the vtables are statics.
unsafe impl Sync for FactoryObj {}

impl Class for FactoryObj {
    const NAME: &'static str = CLASS;
    const IIDS: &'static [Guid] = &[IID_IACTIVATIONFACTORY, IID_IINSTALLEDVOICESSTATIC];
    fn add_ref(&self) -> u32 {
        2
    }
    unsafe fn release(_: *const Self) -> u32 {
        1
    }
}

#[repr(C)]
struct ActivationVtbl {
    base: InspVtbl,
    activate_instance: unsafe extern "system" fn(This, *mut This) -> Hresult,
}

#[repr(C)]
struct VoicesVtbl {
    base: InspVtbl,
    all_voices: unsafe extern "system" fn(This, *mut This) -> Hresult,
    default_voice: unsafe extern "system" fn(This, *mut This) -> Hresult,
}

unsafe extern "system" fn activate_instance(_this: This, out: *mut This) -> Hresult {
    if out.is_null() {
        return E_POINTER;
    }
    // SAFETY: checked non-null.
    unsafe { *out = new_synth() };
    S_OK
}

unsafe extern "system" fn all_voices(_this: This, out: *mut This) -> Hresult {
    out_ref(&VECTOR, out)
}

unsafe extern "system" fn default_voice(_this: This, out: *mut This) -> Hresult {
    out_ref(&VOICE, out)
}

static ACTIVATION_VTBL: ActivationVtbl = ActivationVtbl {
    base: insp::<FactoryObj, 0>(),
    activate_instance,
};

static VOICES_VTBL: VoicesVtbl = VoicesVtbl {
    base: insp::<FactoryObj, 1>(),
    all_voices,
    default_voice,
};

static FACTORY: FactoryObj = FactoryObj {
    vt: [vt(&ACTIVATION_VTBL), vt(&VOICES_VTBL)],
};

// ---------------------------------------------------------------------------------------
// Exports

vmmate_modrt::exports! {
    module SPEECH = "vmmate_speech";
    fn DllGetActivationFactory(class: Hstring, out: *mut This) -> Hresult => get_activation_factory;
    fn DllCanUnloadNow() -> Hresult => can_unload_now;
}

/// Only the synthesizer's class: combase routes to this DLL the classes whose
/// ActivatableClassId names it, and every other class of windows.media.speech stays Wine's.
///
/// # Safety
/// `class` is null or a live HSTRING; `out` is null or writable.
unsafe fn get_activation_factory(class: Hstring, out: *mut This) -> Option<Hresult> {
    if out.is_null() {
        return Some(E_POINTER);
    }
    // SAFETY: checked non-null.
    unsafe { *out = null_mut() };
    // SAFETY: the caller's HSTRING.
    if unsafe { text(class) }.as_deref() != Some(CLASS) {
        return Some(CLASS_E_CLASSNOTAVAILABLE);
    }
    Some(out_ref(&FACTORY, out))
}

/// Never unloaded: the factory, the voice and the list are statics an app may keep.
fn can_unload_now() -> Option<Hresult> {
    Some(S_FALSE)
}

#[cfg(test)]
mod tests;

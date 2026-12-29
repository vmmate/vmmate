//! Shared pieces of vmmate's DirectShow filters (`dshow`: the source splitters, `mpegdec`: the
//! MPEG video decoder): COM references, media type copies, and the pin and media type
//! enumerators. Written from Microsoft's DirectShow documentation.

use std::ffi::c_void;
use std::mem::ManuallyDrop;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, MutexGuard};
use windows::Win32::Foundation::{
    E_INVALIDARG, E_NOINTERFACE, E_OUTOFMEMORY, E_POINTER, S_FALSE, S_OK,
};
use windows::Win32::Media::DirectShow::{
    IEnumMediaTypes, IEnumMediaTypes_Vtbl, IEnumPins, IEnumPins_Vtbl,
};
use windows::Win32::Media::MediaFoundation::AM_MEDIA_TYPE;
use windows::Win32::System::Com::{CoTaskMemAlloc, CoTaskMemFree};
use windows_core::{BOOL, GUID, HRESULT, IUnknown, IUnknown_Vtbl, Interface};

use crate::splitter::MediaType;

pub(super) const MAX_FORMAT: u32 = 1 << 20;

pub(super) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

// ---------------------------------------------------------------------------------------------
// COM pointers and media types

/// An owned reference to a COM object (AddRef'd), usable from any thread: the objects DirectShow
/// hands between filters are free-threaded.
pub(super) struct Com(pub(super) *mut c_void);

// SAFETY: see the type's comment; the pointer is only used through its vtable.
unsafe impl Send for Com {}
unsafe impl Sync for Com {}

impl Com {
    /// Takes over a reference the caller owns.
    pub(super) fn adopt(p: *mut c_void) -> Option<Com> {
        (!p.is_null()).then_some(Com(p))
    }

    /// AddRefs a borrowed pointer.
    ///
    /// # Safety
    /// `p` is null or a live COM object.
    pub(super) unsafe fn borrow(p: *mut c_void) -> Option<Com> {
        if p.is_null() {
            return None;
        }
        // SAFETY: per the contract.
        unsafe { (vt::<IUnknown_Vtbl>(p).AddRef)(p) };
        Some(Com(p))
    }

    pub(super) fn raw(&self) -> *mut c_void {
        self.0
    }

    /// The object's vtable as `T` (the caller knows which interface this pointer is).
    ///
    /// # Safety
    /// The pointer is an interface whose vtable starts like `T`.
    pub(super) unsafe fn vt<T>(&self) -> &T {
        // SAFETY: per the contract.
        unsafe { vt::<T>(self.0) }
    }

    pub(super) fn qi(&self, iid: &GUID) -> Option<Com> {
        let mut out = std::ptr::null_mut();
        // SAFETY: a live object; out is writable.
        let hr = unsafe { (self.vt::<IUnknown_Vtbl>().QueryInterface)(self.0, iid, &mut out) };
        if hr.is_ok() { Com::adopt(out) } else { None }
    }

    /// Hands the reference to the caller (no Release).
    pub(super) fn into_raw(self) -> *mut c_void {
        let p = self.0;
        std::mem::forget(self);
        p
    }
}

impl Clone for Com {
    fn clone(&self) -> Com {
        // SAFETY: a live object.
        unsafe { (self.vt::<IUnknown_Vtbl>().AddRef)(self.0) };
        Com(self.0)
    }
}

impl Drop for Com {
    fn drop(&mut self) {
        // SAFETY: the reference this value owns.
        unsafe { (self.vt::<IUnknown_Vtbl>().Release)(self.0) };
    }
}

/// # Safety
/// `p` is a live COM interface pointer whose vtable starts like `T`.
pub(super) unsafe fn vt<'a, T>(p: *mut c_void) -> &'a T {
    // SAFETY: per the contract (the first field of a COM object is its vtable pointer).
    unsafe { &**(p as *const *const T) }
}

pub(super) fn guid(u: u128) -> GUID {
    GUID::from_u128(u)
}

/// A caller's media type (its format block bounded; pUnk is not kept).
///
/// # Safety
/// `p` is a valid AM_MEDIA_TYPE whose pbFormat holds cbFormat bytes.
pub(super) unsafe fn mt_read(p: *const AM_MEDIA_TYPE) -> MediaType {
    // SAFETY: per the contract.
    unsafe {
        let m = &*p;
        let n = if m.pbFormat.is_null() {
            0
        } else {
            m.cbFormat.min(MAX_FORMAT)
        };
        let format = if n == 0 {
            vec![]
        } else {
            std::slice::from_raw_parts(m.pbFormat, n as usize).to_vec()
        };
        MediaType {
            major: m.majortype.to_u128(),
            sub: m.subtype.to_u128(),
            fixed: m.bFixedSizeSamples.as_bool(),
            temporal: m.bTemporalCompression.as_bool(),
            sample_size: m.lSampleSize,
            format_type: m.formattype.to_u128(),
            format,
        }
    }
}

/// Writes `m` into `out` with a CoTaskMemAlloc'd format block (the caller frees it).
///
/// # Safety
/// `out` is writable.
pub(super) unsafe fn mt_write(m: &MediaType, out: *mut AM_MEDIA_TYPE) -> HRESULT {
    let mut pb = std::ptr::null_mut::<u8>();
    if !m.format.is_empty() {
        // SAFETY: allocation of the format's size, filled below.
        unsafe {
            pb = CoTaskMemAlloc(m.format.len()) as *mut u8;
            if pb.is_null() {
                return E_OUTOFMEMORY;
            }
            std::ptr::copy_nonoverlapping(m.format.as_ptr(), pb, m.format.len());
        }
    }
    // Field by field over zeroed memory: callers compare the structure with memcmp, padding
    // included (x86-64 has 4 bytes after formattype and after cbFormat).
    // SAFETY: per the contract; addr_of_mut writes no padding and drops nothing.
    unsafe {
        std::ptr::write_bytes(out as *mut u8, 0, size_of::<AM_MEDIA_TYPE>());
        std::ptr::addr_of_mut!((*out).majortype).write(guid(m.major));
        std::ptr::addr_of_mut!((*out).subtype).write(guid(m.sub));
        std::ptr::addr_of_mut!((*out).bFixedSizeSamples).write(BOOL::from(m.fixed));
        std::ptr::addr_of_mut!((*out).bTemporalCompression).write(BOOL::from(m.temporal));
        std::ptr::addr_of_mut!((*out).lSampleSize).write(m.sample_size);
        std::ptr::addr_of_mut!((*out).formattype).write(guid(m.format_type));
        std::ptr::addr_of_mut!((*out).cbFormat).write(m.format.len() as u32);
        std::ptr::addr_of_mut!((*out).pbFormat).write(pb);
    }
    S_OK
}

/// A CoTaskMemAlloc'd AM_MEDIA_TYPE (DeleteMediaType frees it).
pub(super) fn mt_alloc(m: &MediaType) -> *mut AM_MEDIA_TYPE {
    // SAFETY: allocation of one AM_MEDIA_TYPE, initialised by mt_write or freed.
    unsafe {
        let p = CoTaskMemAlloc(size_of::<AM_MEDIA_TYPE>()) as *mut AM_MEDIA_TYPE;
        if p.is_null() {
            return p;
        }
        if mt_write(m, p).is_err() {
            CoTaskMemFree(Some(p as *const c_void));
            return std::ptr::null_mut();
        }
        p
    }
}

/// Frees a media type from a peer's enumerator (format block, pUnk, the structure).
///
/// # Safety
/// `p` is null or a CoTaskMemAlloc'd AM_MEDIA_TYPE.
pub(super) unsafe fn mt_delete(p: *mut AM_MEDIA_TYPE) {
    if p.is_null() {
        return;
    }
    // SAFETY: per the contract.
    unsafe {
        if !(*p).pbFormat.is_null() {
            CoTaskMemFree(Some((*p).pbFormat as *const c_void));
        }
        ManuallyDrop::drop(&mut (*p).pUnk);
        CoTaskMemFree(Some(p as *const c_void));
    }
}

/// Same type for QueryAccept: major, subtype, format type and format block (sample size,
/// fixed-size and temporal-compression flags do not matter).
pub(super) fn same_type(a: &MediaType, b: &MediaType) -> bool {
    a.major == b.major && a.sub == b.sub && a.format_type == b.format_type && a.format == b.format
}

/// A connection type with a wildcard: no major type or no format type.
pub(super) fn is_partial(m: &MediaType) -> bool {
    m.major == 0 || m.format_type == 0
}

/// `have` fits the partial type `want` (GUID_NULL fields match anything).
pub(super) fn fits(want: Option<&MediaType>, have: &MediaType) -> bool {
    let Some(w) = want else { return true };
    (w.major == 0 || w.major == have.major)
        && (w.sub == 0 || w.sub == have.sub)
        && (w.format_type == 0 || w.format_type == have.format_type)
}

pub(super) fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().collect()
}

/// CoTaskMemAlloc'd copy of `s` with a terminating NUL.
pub(super) fn task_string(s: &[u16]) -> *mut u16 {
    // SAFETY: allocation of len + 1 code units, all written.
    unsafe {
        let p = CoTaskMemAlloc((s.len() + 1) * 2) as *mut u16;
        if !p.is_null() {
            std::ptr::copy_nonoverlapping(s.as_ptr(), p, s.len());
            *p.add(s.len()) = 0;
        }
        p
    }
}

/// The NUL-terminated string at `p` (at most 1024 code units).
///
/// # Safety
/// `p` is null or a NUL-terminated UTF-16 string.
pub(super) unsafe fn read_wstr(p: *const u16) -> Vec<u16> {
    let mut v = vec![];
    if p.is_null() {
        return v;
    }
    // SAFETY: per the contract, read up to the NUL.
    unsafe {
        while v.len() < 1024 {
            let c = *p.add(v.len());
            if c == 0 {
                break;
            }
            v.push(c);
        }
    }
    v
}

pub(super) fn copy_name(dst: &mut [u16; 128], s: &[u16]) {
    let n = s.len().min(127);
    dst[..n].copy_from_slice(&s[..n]);
    dst[n] = 0;
}

// ---------------------------------------------------------------------------------------------
// Enumerators

/// The pins of a filter in enumeration order, each a borrowed IPin pointer (`ctx` is the filter).
pub(super) type PinList = unsafe fn(*const c_void) -> Vec<*mut c_void>;

#[repr(C)]
pub(super) struct EnumPins {
    vtbl: &'static IEnumPins_Vtbl,
    refs: AtomicU32,
    /// The filter's controlling unknown (a reference held).
    owner: Com,
    ctx: *const c_void,
    list: PinList,
    /// (position, the pin count when created or reset)
    pos: Mutex<(usize, usize)>,
}

impl EnumPins {
    /// A new enumerator over `list(ctx)`, holding a reference to `owner` (a live IUnknown).
    pub(super) fn create(
        owner: *mut c_void,
        ctx: *const c_void,
        list: PinList,
        pos: usize,
        count: usize,
    ) -> *mut c_void {
        // SAFETY: owner is the filter's live controlling unknown.
        let Some(owner) = (unsafe { Com::borrow(owner) }) else {
            return std::ptr::null_mut();
        };
        Box::into_raw(Box::new(EnumPins {
            vtbl: &ENUM_PINS_VTBL,
            refs: AtomicU32::new(1),
            owner,
            ctx,
            list,
            pos: Mutex::new((pos, count)),
        })) as *mut c_void
    }
}

unsafe fn enum_pins<'a>(this: *mut c_void) -> &'a EnumPins {
    // SAFETY: a live enumerator.
    unsafe { &*(this as *const EnumPins) }
}

unsafe extern "system" fn ep_qi(
    this: *mut c_void,
    iid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    if iid.is_null() || out.is_null() {
        return E_POINTER;
    }
    // SAFETY: checked pointers.
    unsafe {
        if *iid == IUnknown::IID || *iid == IEnumPins::IID {
            ep_add(this);
            *out = this;
            return S_OK;
        }
        *out = std::ptr::null_mut();
    }
    E_NOINTERFACE
}

unsafe extern "system" fn ep_add(this: *mut c_void) -> u32 {
    // SAFETY: a live enumerator.
    unsafe { enum_pins(this).refs.fetch_add(1, Ordering::Relaxed) + 1 }
}

unsafe extern "system" fn ep_rel(this: *mut c_void) -> u32 {
    // SAFETY: a live enumerator; freed (with its owner reference) on its last reference.
    unsafe {
        let n = enum_pins(this).refs.fetch_sub(1, Ordering::Release) - 1;
        if n == 0 {
            std::sync::atomic::fence(Ordering::Acquire);
            drop(Box::from_raw(this as *mut EnumPins));
        }
        n
    }
}

unsafe extern "system" fn ep_next(
    this: *mut c_void,
    n: u32,
    pins: *mut *mut c_void,
    fetched: *mut u32,
) -> HRESULT {
    if pins.is_null() {
        return E_POINTER;
    }
    if n > 1 && fetched.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: a live enumerator; pins holds n entries; each pin is a live COM object.
    unsafe {
        let e = enum_pins(this);
        let list = (e.list)(e.ctx);
        let mut pos = lock(&e.pos);
        let mut i = 0u32;
        while i < n && pos.0 < pos.1 && pos.0 < list.len() {
            let p = list[pos.0];
            (vt::<IUnknown_Vtbl>(p).AddRef)(p);
            *pins.add(i as usize) = p;
            pos.0 += 1;
            i += 1;
        }
        if !fetched.is_null() {
            *fetched = i;
        }
        if i == n { S_OK } else { S_FALSE }
    }
}

unsafe extern "system" fn ep_skip(this: *mut c_void, n: u32) -> HRESULT {
    // SAFETY: a live enumerator.
    let e = unsafe { enum_pins(this) };
    let mut pos = lock(&e.pos);
    match pos.0.checked_add(n as usize) {
        Some(to) if to <= pos.1 => {
            pos.0 = to;
            S_OK
        }
        _ => S_FALSE,
    }
}

unsafe extern "system" fn ep_reset(this: *mut c_void) -> HRESULT {
    // SAFETY: a live enumerator.
    unsafe {
        let e = enum_pins(this);
        let count = (e.list)(e.ctx).len();
        *lock(&e.pos) = (0, count);
    }
    S_OK
}

unsafe extern "system" fn ep_clone(this: *mut c_void, out: *mut *mut c_void) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }
    // SAFETY: a live enumerator; checked pointer.
    unsafe {
        let e = enum_pins(this);
        let (pos, count) = *lock(&e.pos);
        *out = EnumPins::create(e.owner.raw(), e.ctx, e.list, pos, count);
        if (*out).is_null() {
            return E_OUTOFMEMORY;
        }
    }
    S_OK
}

static ENUM_PINS_VTBL: IEnumPins_Vtbl = IEnumPins_Vtbl {
    base__: IUnknown_Vtbl {
        QueryInterface: ep_qi,
        AddRef: ep_add,
        Release: ep_rel,
    },
    Next: ep_next,
    Skip: ep_skip,
    Reset: ep_reset,
    Clone: ep_clone,
};

#[repr(C)]
pub(super) struct EnumTypes {
    vtbl: &'static IEnumMediaTypes_Vtbl,
    refs: AtomicU32,
    owner: Com,
    types: Vec<MediaType>,
    pos: Mutex<usize>,
}

impl EnumTypes {
    /// A new enumerator over `types`, holding a reference to `owner` (a live IUnknown).
    pub(super) fn create(owner: *mut c_void, types: Vec<MediaType>, pos: usize) -> *mut c_void {
        // SAFETY: owner is the filter's live controlling unknown.
        let Some(owner) = (unsafe { Com::borrow(owner) }) else {
            return std::ptr::null_mut();
        };
        Box::into_raw(Box::new(EnumTypes {
            vtbl: &ENUM_TYPES_VTBL,
            refs: AtomicU32::new(1),
            owner,
            types,
            pos: Mutex::new(pos),
        })) as *mut c_void
    }
}

unsafe fn enum_types<'a>(this: *mut c_void) -> &'a EnumTypes {
    // SAFETY: a live enumerator.
    unsafe { &*(this as *const EnumTypes) }
}

unsafe extern "system" fn et_qi(
    this: *mut c_void,
    iid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    if iid.is_null() || out.is_null() {
        return E_POINTER;
    }
    // SAFETY: checked pointers.
    unsafe {
        if *iid == IUnknown::IID || *iid == IEnumMediaTypes::IID {
            et_add(this);
            *out = this;
            return S_OK;
        }
        *out = std::ptr::null_mut();
    }
    E_NOINTERFACE
}

unsafe extern "system" fn et_add(this: *mut c_void) -> u32 {
    // SAFETY: a live enumerator.
    unsafe { enum_types(this).refs.fetch_add(1, Ordering::Relaxed) + 1 }
}

unsafe extern "system" fn et_rel(this: *mut c_void) -> u32 {
    // SAFETY: a live enumerator; freed on its last reference.
    unsafe {
        let n = enum_types(this).refs.fetch_sub(1, Ordering::Release) - 1;
        if n == 0 {
            std::sync::atomic::fence(Ordering::Acquire);
            drop(Box::from_raw(this as *mut EnumTypes));
        }
        n
    }
}

unsafe extern "system" fn et_next(
    this: *mut c_void,
    n: u32,
    out: *mut *mut AM_MEDIA_TYPE,
    fetched: *mut u32,
) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }
    if n > 1 && fetched.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: a live enumerator; out holds n entries.
    unsafe {
        let e = enum_types(this);
        let mut pos = lock(&e.pos);
        let mut i = 0u32;
        while i < n && *pos < e.types.len() {
            let m = mt_alloc(&e.types[*pos]);
            if m.is_null() {
                break;
            }
            *out.add(i as usize) = m;
            *pos += 1;
            i += 1;
        }
        if !fetched.is_null() {
            *fetched = i;
        }
        if i == n { S_OK } else { S_FALSE }
    }
}

unsafe extern "system" fn et_skip(this: *mut c_void, n: u32) -> HRESULT {
    // SAFETY: a live enumerator.
    let e = unsafe { enum_types(this) };
    let mut pos = lock(&e.pos);
    let to = pos.saturating_add(n as usize);
    *pos = to.min(e.types.len());
    if to <= e.types.len() { S_OK } else { S_FALSE }
}

unsafe extern "system" fn et_reset(this: *mut c_void) -> HRESULT {
    // SAFETY: a live enumerator.
    *lock(&unsafe { enum_types(this) }.pos) = 0;
    S_OK
}

unsafe extern "system" fn et_clone(this: *mut c_void, out: *mut *mut c_void) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }
    // SAFETY: a live enumerator; checked pointer.
    unsafe {
        let e = enum_types(this);
        let pos = *lock(&e.pos);
        *out = EnumTypes::create(e.owner.raw(), e.types.clone(), pos);
        if (*out).is_null() {
            return E_OUTOFMEMORY;
        }
    }
    S_OK
}

static ENUM_TYPES_VTBL: IEnumMediaTypes_Vtbl = IEnumMediaTypes_Vtbl {
    base__: IUnknown_Vtbl {
        QueryInterface: et_qi,
        AddRef: et_add,
        Release: et_rel,
    },
    Next: et_next,
    Skip: et_skip,
    Reset: et_reset,
    Clone: et_clone,
};

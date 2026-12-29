//! The small objects the Windows Media sync reader (`super::wmreader`) hands out: sample buffers
//! (INSSBuffer), output media properties (IWMOutputMediaProps) and stream configurations
//! (IWMStreamConfig with its IWMMediaProps face), and the WM_MEDIA_TYPE layout helpers. Written
//! from the Windows Media Format SDK documentation.

use super::wmtypes::DmoType;
use std::ffi::c_void;
use std::mem::offset_of;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};
use windows::Win32::Foundation::{E_FAIL, E_INVALIDARG, E_NOINTERFACE, E_NOTIMPL, E_POINTER, S_OK};
use windows::Win32::Media::DxMediaObjects::DMO_MEDIA_TYPE;
use windows::Win32::Media::WindowsMediaFormat::*;
use windows_core::{GUID, HRESULT, IUnknown, IUnknown_Vtbl, Interface, PCWSTR, PWSTR};

pub const ASF_E_BUFFERTOOSMALL: HRESULT = HRESULT(0xC00D_07D1_u32 as i32);
/// Largest media type format block taken from a caller.
const MAX_FORMAT: u32 = 1 << 20;

/// Writes `t` as a WM_MEDIA_TYPE with its format block right after it (`*size` bytes there):
/// the size protocol of IWMMediaProps::GetMediaType.
///
/// # Safety
/// `size` is null or writable; `out`, when not null, holds `*size` writable bytes.
pub unsafe fn write_wm_type(t: &DmoType, out: *mut WM_MEDIA_TYPE, size: *mut u32) -> HRESULT {
    if size.is_null() {
        return E_POINTER;
    }
    let head = size_of::<WM_MEDIA_TYPE>();
    let need = head + t.format.len();
    // SAFETY: per the contract.
    unsafe {
        if out.is_null() {
            *size = need as u32;
            return S_OK;
        }
        if (*size as usize) < need {
            *size = need as u32;
            return ASF_E_BUFFERTOOSMALL;
        }
        let fmt = (out as *mut u8).add(head);
        let m = WM_MEDIA_TYPE {
            majortype: t.major,
            subtype: t.subtype,
            bFixedSizeSamples: t.fixed.into(),
            bTemporalCompression: t.temporal.into(),
            lSampleSize: t.sample_size,
            formattype: t.formattype,
            pUnk: std::mem::ManuallyDrop::new(None),
            cbFormat: t.format.len() as u32,
            pbFormat: if t.format.is_empty() {
                std::ptr::null_mut()
            } else {
                fmt
            },
        };
        std::ptr::write_unaligned(out, m);
        if !t.format.is_empty() {
            std::ptr::copy_nonoverlapping(t.format.as_ptr(), fmt, t.format.len());
        }
        *size = need as u32;
    }
    S_OK
}

/// Copies a caller's WM_MEDIA_TYPE (same layout as DMO_MEDIA_TYPE); None when its format block
/// is implausibly large.
///
/// # Safety
/// `p` points to a WM_MEDIA_TYPE whose pbFormat (when not null) holds cbFormat bytes.
pub unsafe fn read_wm_type(p: *const WM_MEDIA_TYPE) -> Option<DmoType> {
    // SAFETY: per the contract; a caller's buffer may be unaligned, so the structure is copied
    // first (pUnk is a bitwise copy, never released); the layouts are the same structure.
    unsafe {
        let m = std::mem::ManuallyDrop::new(std::ptr::read_unaligned(p));
        if m.cbFormat > MAX_FORMAT {
            return None;
        }
        DmoType::read(&*m as *const WM_MEDIA_TYPE as *const DMO_MEDIA_TYPE)
    }
}

/// Reads the media type of any IWMMediaProps (ours or the caller's) through its vtable.
///
/// # Safety
/// `props` is a live IWMMediaProps (or derived) pointer.
pub unsafe fn props_type(props: *mut c_void) -> Result<DmoType, HRESULT> {
    // SAFETY: per the contract: the object's first word is its IWMMediaProps vtable.
    unsafe {
        let vt = &**(props as *const *const IWMMediaProps_Vtbl);
        let mut size = 0u32;
        let hr = (vt.GetMediaType)(props, std::ptr::null_mut(), &mut size);
        if hr.is_err() {
            return Err(hr);
        }
        let head = size_of::<WM_MEDIA_TYPE>() as u32;
        if size < head || size > head + MAX_FORMAT {
            return Err(E_FAIL);
        }
        // u64 storage keeps the structure aligned
        let mut buf = vec![0u64; (size as usize).div_ceil(8)];
        let mut got = size;
        let hr = (vt.GetMediaType)(props, buf.as_mut_ptr() as *mut WM_MEDIA_TYPE, &mut got);
        if hr.is_err() {
            return Err(hr);
        }
        let m = buf.as_ptr() as *const WM_MEDIA_TYPE;
        // the format block must lie inside what the object wrote
        let start = buf.as_ptr() as usize;
        let end = start + size as usize;
        let pb = std::ptr::addr_of!((*m).pbFormat).read() as usize;
        let cb = std::ptr::addr_of!((*m).cbFormat).read() as usize;
        if cb != 0 && (pb < start || pb.checked_add(cb).is_none_or(|e| e > end)) {
            return Err(E_FAIL);
        }
        read_wm_type(m).ok_or(E_FAIL)
    }
}

// ---- INSSBuffer ----

/// A sample buffer. Only shared references to it are ever made (an application may call it from
/// several threads): the length is atomic and the bytes are reached through a raw pointer to
/// their own allocation, which only the application writes after the buffer is handed out.
#[repr(C)]
pub struct Buffer {
    vtbl: &'static INSSBuffer_Vtbl,
    refs: AtomicU32,
    data: *mut u8,
    cap: usize,
    len: AtomicU32,
}

impl Drop for Buffer {
    fn drop(&mut self) {
        // SAFETY: the boxed slice `new_buffer` leaked, freed once.
        drop(unsafe { Box::from_raw(std::ptr::slice_from_raw_parts_mut(self.data, self.cap)) });
    }
}

/// A new sample buffer holding `data` (its capacity is its length): one reference, as a raw
/// INSSBuffer pointer.
pub fn new_buffer(data: Vec<u8>) -> *mut c_void {
    let len = data.len() as u32;
    let bytes = Box::into_raw(data.into_boxed_slice());
    Box::into_raw(Box::new(Buffer {
        vtbl: &BUFFER_VTBL,
        refs: AtomicU32::new(1),
        data: bytes as *mut u8,
        cap: bytes.len(),
        len: AtomicU32::new(len),
    })) as *mut c_void
}

unsafe fn buf<'a>(this: *mut c_void) -> &'a Buffer {
    // SAFETY: `this` is a live Buffer (the vtable's object).
    unsafe { &*(this as *const Buffer) }
}

unsafe extern "system" fn b_qi(
    this: *mut c_void,
    iid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    if iid.is_null() || out.is_null() {
        return E_POINTER;
    }
    // SAFETY: checked pointers.
    unsafe {
        if *iid == IUnknown::IID || *iid == INSSBuffer::IID {
            b_add(this);
            *out = this;
            S_OK
        } else {
            *out = std::ptr::null_mut();
            E_NOINTERFACE
        }
    }
}

unsafe extern "system" fn b_add(this: *mut c_void) -> u32 {
    unsafe { buf(this) }.refs.fetch_add(1, Ordering::Relaxed) + 1
}

unsafe extern "system" fn b_rel(this: *mut c_void) -> u32 {
    let n = unsafe { buf(this) }.refs.fetch_sub(1, Ordering::Release) - 1;
    if n == 0 {
        std::sync::atomic::fence(Ordering::Acquire);
        // SAFETY: the last reference to a boxed Buffer.
        drop(unsafe { Box::from_raw(this as *mut Buffer) });
    }
    n
}

unsafe extern "system" fn b_get_len(this: *mut c_void, out: *mut u32) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }
    // SAFETY: checked pointer.
    unsafe { *out = buf(this).len.load(Ordering::Relaxed) };
    S_OK
}

unsafe extern "system" fn b_set_len(this: *mut c_void, len: u32) -> HRESULT {
    let b = unsafe { buf(this) };
    if len as usize > b.cap {
        return E_INVALIDARG;
    }
    b.len.store(len, Ordering::Relaxed);
    S_OK
}

unsafe extern "system" fn b_max(this: *mut c_void, out: *mut u32) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }
    // SAFETY: checked pointer.
    unsafe { *out = buf(this).cap as u32 };
    S_OK
}

unsafe extern "system" fn b_get(this: *mut c_void, out: *mut *mut u8) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }
    // SAFETY: checked pointer.
    unsafe { *out = buf(this).data };
    S_OK
}

unsafe extern "system" fn b_get_both(
    this: *mut c_void,
    data: *mut *mut u8,
    len: *mut u32,
) -> HRESULT {
    if data.is_null() || len.is_null() {
        return E_POINTER;
    }
    // SAFETY: checked pointers.
    unsafe {
        let b = buf(this);
        *data = b.data;
        *len = b.len.load(Ordering::Relaxed);
    }
    S_OK
}

static BUFFER_VTBL: INSSBuffer_Vtbl = INSSBuffer_Vtbl {
    base__: IUnknown_Vtbl {
        QueryInterface: b_qi,
        AddRef: b_add,
        Release: b_rel,
    },
    GetLength: b_get_len,
    SetLength: b_set_len,
    GetMaxLength: b_max,
    GetBuffer: b_get,
    GetBufferAndLength: b_get_both,
};

/// Copies `data` into a caller-allocated INSSBuffer (checked against its capacity) and sets its
/// length.
///
/// # Safety
/// `b` is a live INSSBuffer pointer.
pub unsafe fn fill_buffer(b: *mut c_void, data: &[u8]) -> HRESULT {
    // SAFETY: per the contract: calls through the buffer's own vtable.
    unsafe {
        let vt = &**(b as *const *const INSSBuffer_Vtbl);
        let mut cap = 0u32;
        let hr = (vt.GetMaxLength)(b, &mut cap);
        if hr.is_err() {
            return hr;
        }
        if (cap as usize) < data.len() {
            return ASF_E_BUFFERTOOSMALL;
        }
        let mut p: *mut u8 = std::ptr::null_mut();
        let hr = (vt.GetBuffer)(b, &mut p);
        if hr.is_err() {
            return hr;
        }
        if p.is_null() && !data.is_empty() {
            return E_POINTER;
        }
        if !data.is_empty() {
            std::ptr::copy_nonoverlapping(data.as_ptr(), p, data.len());
        }
        (vt.SetLength)(b, data.len() as u32)
    }
}

// ---- IWMOutputMediaProps ----

#[repr(C)]
pub struct OutputProps {
    vtbl: &'static IWMOutputMediaProps_Vtbl,
    refs: AtomicU32,
    major: GUID,
    t: Mutex<DmoType>,
}

/// A new IWMOutputMediaProps holding `t` (one reference).
pub fn new_output_props(t: DmoType) -> *mut c_void {
    Box::into_raw(Box::new(OutputProps {
        vtbl: &OP_VTBL,
        refs: AtomicU32::new(1),
        major: t.major,
        t: Mutex::new(t),
    })) as *mut c_void
}

unsafe fn op<'a>(this: *mut c_void) -> &'a OutputProps {
    // SAFETY: `this` is a live OutputProps.
    unsafe { &*(this as *const OutputProps) }
}

unsafe extern "system" fn op_qi(
    this: *mut c_void,
    iid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    if iid.is_null() || out.is_null() {
        return E_POINTER;
    }
    // SAFETY: checked pointers.
    unsafe {
        if *iid == IUnknown::IID || *iid == IWMMediaProps::IID || *iid == IWMOutputMediaProps::IID {
            op_add(this);
            *out = this;
            S_OK
        } else {
            *out = std::ptr::null_mut();
            E_NOINTERFACE
        }
    }
}

unsafe extern "system" fn op_add(this: *mut c_void) -> u32 {
    unsafe { op(this) }.refs.fetch_add(1, Ordering::Relaxed) + 1
}

unsafe extern "system" fn op_rel(this: *mut c_void) -> u32 {
    let n = unsafe { op(this) }.refs.fetch_sub(1, Ordering::Release) - 1;
    if n == 0 {
        std::sync::atomic::fence(Ordering::Acquire);
        // SAFETY: the last reference.
        drop(unsafe { Box::from_raw(this as *mut OutputProps) });
    }
    n
}

unsafe extern "system" fn op_type(this: *mut c_void, out: *mut GUID) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }
    // SAFETY: checked pointer.
    unsafe { *out = op(this).major };
    S_OK
}

unsafe extern "system" fn op_get(
    this: *mut c_void,
    out: *mut WM_MEDIA_TYPE,
    size: *mut u32,
) -> HRESULT {
    let t = unsafe { op(this) }
        .t
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    // SAFETY: the caller's buffer of *size bytes.
    unsafe { write_wm_type(&t, out, size) }
}

unsafe extern "system" fn op_set(this: *mut c_void, t: *const WM_MEDIA_TYPE) -> HRESULT {
    if t.is_null() {
        return E_POINTER;
    }
    let o = unsafe { op(this) };
    // SAFETY: the caller's type.
    let Some(n) = (unsafe { read_wm_type(t) }) else {
        return E_FAIL;
    };
    if n.major != o.major {
        return E_FAIL;
    }
    *o.t.lock().unwrap_or_else(|e| e.into_inner()) = n;
    S_OK
}

unsafe extern "system" fn op_names(_: *mut c_void, _: PWSTR, len: *mut u16) -> HRESULT {
    if len.is_null() {
        return E_POINTER;
    }
    E_NOTIMPL
}

static OP_VTBL: IWMOutputMediaProps_Vtbl = IWMOutputMediaProps_Vtbl {
    base__: IWMMediaProps_Vtbl {
        base__: IUnknown_Vtbl {
            QueryInterface: op_qi,
            AddRef: op_add,
            Release: op_rel,
        },
        GetType: op_type,
        GetMediaType: op_get,
        SetMediaType: op_set,
    },
    GetStreamGroupName: op_names,
    GetConnectionName: op_names,
};

// ---- IWMStreamConfig (+ IWMMediaProps) ----

#[repr(C)]
pub struct StreamConfig {
    cfg: &'static IWMStreamConfig_Vtbl,
    props: &'static IWMMediaProps_Vtbl,
    refs: AtomicU32,
    number: u16,
    bitrate: u32,
    t: DmoType,
}

/// A new IWMStreamConfig for stream `number` of type `t` (one reference).
pub fn new_stream_config(number: u16, bitrate: u32, t: DmoType) -> *mut c_void {
    let p = Box::into_raw(Box::new(StreamConfig {
        cfg: &SC_VTBL,
        props: &SCP_VTBL,
        refs: AtomicU32::new(1),
        number,
        bitrate,
        t,
    }));
    // SAFETY: the config face is the object's first field.
    unsafe { (p as *mut u8).add(offset_of!(StreamConfig, cfg)) as *mut c_void }
}

macro_rules! sc_from {
    ($p:expr, $field:ident) => {
        // SAFETY: `$p` points at the `$field` vtable pointer of a live StreamConfig.
        {
            #[allow(unused_unsafe)]
            let r = unsafe {
                &*(($p as *mut u8).sub(offset_of!(StreamConfig, $field)) as *const StreamConfig)
            };
            r
        }
    };
}

unsafe fn sc_query(o: &StreamConfig, iid: *const GUID, out: *mut *mut c_void) -> HRESULT {
    if iid.is_null() || out.is_null() {
        return E_POINTER;
    }
    let base = o as *const StreamConfig as *mut u8;
    // SAFETY: checked pointers; faces are fields of the live object.
    unsafe {
        let off = if *iid == IUnknown::IID || *iid == IWMStreamConfig::IID {
            offset_of!(StreamConfig, cfg)
        } else if *iid == IWMMediaProps::IID {
            offset_of!(StreamConfig, props)
        } else {
            *out = std::ptr::null_mut();
            return E_NOINTERFACE;
        };
        o.refs.fetch_add(1, Ordering::Relaxed);
        *out = base.add(off) as *mut c_void;
    }
    S_OK
}

unsafe fn sc_release(o: &StreamConfig) -> u32 {
    let n = o.refs.fetch_sub(1, Ordering::Release) - 1;
    if n == 0 {
        std::sync::atomic::fence(Ordering::Acquire);
        // SAFETY: the last reference to the boxed object.
        drop(unsafe { Box::from_raw(o as *const StreamConfig as *mut StreamConfig) });
    }
    n
}

unsafe extern "system" fn sc_qi(
    this: *mut c_void,
    iid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    unsafe { sc_query(sc_from!(this, cfg), iid, out) }
}
unsafe extern "system" fn sc_add(this: *mut c_void) -> u32 {
    sc_from!(this, cfg).refs.fetch_add(1, Ordering::Relaxed) + 1
}
unsafe extern "system" fn sc_rel(this: *mut c_void) -> u32 {
    unsafe { sc_release(sc_from!(this, cfg)) }
}
unsafe extern "system" fn scp_qi(
    this: *mut c_void,
    iid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    unsafe { sc_query(sc_from!(this, props), iid, out) }
}
unsafe extern "system" fn scp_add(this: *mut c_void) -> u32 {
    sc_from!(this, props).refs.fetch_add(1, Ordering::Relaxed) + 1
}
unsafe extern "system" fn scp_rel(this: *mut c_void) -> u32 {
    unsafe { sc_release(sc_from!(this, props)) }
}

unsafe extern "system" fn sc_type(this: *mut c_void, out: *mut GUID) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }
    // SAFETY: checked pointer.
    unsafe { *out = sc_from!(this, cfg).t.major };
    S_OK
}

unsafe extern "system" fn sc_number(this: *mut c_void, out: *mut u16) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }
    // SAFETY: checked pointer.
    unsafe { *out = sc_from!(this, cfg).number };
    S_OK
}

unsafe extern "system" fn sc_set_number(_: *mut c_void, _: u16) -> HRESULT {
    E_NOTIMPL
}

unsafe extern "system" fn sc_get_name(_: *mut c_void, _: PWSTR, len: *mut u16) -> HRESULT {
    if len.is_null() {
        return E_POINTER;
    }
    E_NOTIMPL
}

unsafe extern "system" fn sc_set_name(_: *mut c_void, _: PCWSTR) -> HRESULT {
    E_NOTIMPL
}

unsafe extern "system" fn sc_bitrate(this: *mut c_void, out: *mut u32) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }
    // SAFETY: checked pointer.
    unsafe { *out = sc_from!(this, cfg).bitrate };
    S_OK
}

unsafe extern "system" fn sc_set_u32(_: *mut c_void, _: u32) -> HRESULT {
    E_NOTIMPL
}

unsafe extern "system" fn sc_window(_: *mut c_void, out: *mut u32) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }
    // SAFETY: checked pointer.
    unsafe { *out = 0 };
    S_OK
}

unsafe extern "system" fn scp_type(this: *mut c_void, out: *mut GUID) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }
    // SAFETY: checked pointer.
    unsafe { *out = sc_from!(this, props).t.major };
    S_OK
}

unsafe extern "system" fn scp_get(
    this: *mut c_void,
    out: *mut WM_MEDIA_TYPE,
    size: *mut u32,
) -> HRESULT {
    // SAFETY: the caller's buffer of *size bytes.
    unsafe { write_wm_type(&sc_from!(this, props).t, out, size) }
}

unsafe extern "system" fn scp_set(_: *mut c_void, t: *const WM_MEDIA_TYPE) -> HRESULT {
    if t.is_null() {
        return E_POINTER;
    }
    E_NOTIMPL
}

static SC_VTBL: IWMStreamConfig_Vtbl = IWMStreamConfig_Vtbl {
    base__: IUnknown_Vtbl {
        QueryInterface: sc_qi,
        AddRef: sc_add,
        Release: sc_rel,
    },
    GetStreamType: sc_type,
    GetStreamNumber: sc_number,
    SetStreamNumber: sc_set_number,
    GetStreamName: sc_get_name,
    SetStreamName: sc_set_name,
    GetConnectionName: sc_get_name,
    SetConnectionName: sc_set_name,
    GetBitrate: sc_bitrate,
    SetBitrate: sc_set_u32,
    GetBufferWindow: sc_window,
    SetBufferWindow: sc_set_u32,
};

static SCP_VTBL: IWMMediaProps_Vtbl = IWMMediaProps_Vtbl {
    base__: IUnknown_Vtbl {
        QueryInterface: scp_qi,
        AddRef: scp_add,
        Release: scp_rel,
    },
    GetType: scp_type,
    GetMediaType: scp_get,
    SetMediaType: scp_set,
};

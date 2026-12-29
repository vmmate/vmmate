//! `CLSID_CColorConvertDMO` (the colour converter) and `CLSID_VideoProcessorMFT` (the video
//! processor, system-memory path): one uncompressed frame in, one converted frame out, on the
//! crate's frame conversion (`color.rs`). Behaviour from Microsoft's documentation of both
//! classes, checked against Wine's mf transform tests:
//! - both hold one input sample (MF_E_NOTACCEPTING until its output is taken);
//! - RGB frames are top-down by default in the colour converter and bottom-up (negative default
//!   stride) in the video processor, unless the type's MF_MT_DEFAULT_STRIDE says otherwise;
//! - the video processor scales the input's minimum display aperture (or whole frame) onto the
//!   output's, and writes into IMF2DBuffer buffers at their pitch.
//!
//! Not yet: the DMO face (IMediaObject) and IPropertyStore of the colour converter; mirroring,
//! rotation and the D3D11 path of the video processor (M3).

use super::types;
use crate::color::{self, Format, Frame, FrameMut, Matrix, Options};
use std::ffi::c_void;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};
use windows::Win32::Foundation::{
    CLASS_E_NOAGGREGATION, E_FAIL, E_INVALIDARG, E_NOINTERFACE, E_NOTIMPL, E_OUTOFMEMORY,
    E_POINTER, RECT, S_FALSE, S_OK, SIZE,
};
use windows::Win32::Media::DxMediaObjects::*;
use windows::Win32::Media::MediaFoundation::*;
use windows_core::{GUID, HRESULT, IUnknown, IUnknown_Vtbl, Interface};

pub const CLSID_COLOR_CONVERT_DMO: GUID = GUID::from_u128(0x98230571_0087_4204_b020_3282538e57d3);
/// MEDIASUBTYPE_RGB8 (DirectShow), as the colour converter enumerates it.
const MEDIASUBTYPE_RGB8: GUID = GUID::from_u128(0xe436eb7a_524f_11ce_9f53_0020af0ba770);

const fn fourcc(s: &[u8; 4]) -> GUID {
    GUID::from_values(
        u32::from_le_bytes(*s),
        0x0000,
        0x0010,
        [0x80, 0x00, 0x00, 0xaa, 0x00, 0x38, 0x9b, 0x71],
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    ColorConverter,
    VideoProcessor,
}

/// The colour converter's input subtypes (MFT registration and enumeration order).
pub const CC_INPUTS: [GUID; 20] = [
    MFVideoFormat_YV12,
    MFVideoFormat_YUY2,
    MFVideoFormat_UYVY,
    MFVideoFormat_AYUV,
    MFVideoFormat_NV12,
    MFVideoFormat_RGB32,
    MFVideoFormat_RGB565,
    MFVideoFormat_I420,
    MFVideoFormat_IYUV,
    MFVideoFormat_YVYU,
    MFVideoFormat_RGB24,
    MFVideoFormat_RGB555,
    MEDIASUBTYPE_RGB8,
    fourcc(b"V216"),
    // MEDIASUBTYPE_V410 (wmcodecdsp.h): upper-case 'V410', unlike the video processor's MFVideoFormat_v410
    fourcc(b"V410"),
    MFVideoFormat_NV11,
    MFVideoFormat_Y41P,
    MFVideoFormat_Y41T,
    MFVideoFormat_Y42T,
    MFVideoFormat_YVU9,
];

/// The video processor's input subtypes (enumeration order; Windows 10 additions left out).
pub const VP_INPUTS: [GUID; 22] = [
    MFVideoFormat_IYUV,
    MFVideoFormat_YV12,
    MFVideoFormat_NV12,
    MFVideoFormat_420O,
    MFVideoFormat_UYVY,
    MFVideoFormat_YUY2,
    fourcc(b"P208"),
    MFVideoFormat_NV11,
    MFVideoFormat_AYUV,
    MFVideoFormat_ARGB32,
    MFVideoFormat_RGB32,
    MFVideoFormat_RGB24,
    MFVideoFormat_I420,
    MFVideoFormat_YVYU,
    MFVideoFormat_RGB555,
    MFVideoFormat_RGB565,
    MFVideoFormat_RGB8,
    MFVideoFormat_Y216,
    MFVideoFormat_v410,
    MFVideoFormat_Y41P,
    MFVideoFormat_Y41T,
    MFVideoFormat_Y42T,
];

/// The video processor's output subtypes (what it enumerates once an input type is set).
const VP_OUTPUTS: [GUID; 11] = [
    MFVideoFormat_YUY2,
    MFVideoFormat_IYUV,
    MFVideoFormat_I420,
    MFVideoFormat_NV12,
    MFVideoFormat_RGB24,
    MFVideoFormat_ARGB32,
    MFVideoFormat_RGB32,
    MFVideoFormat_YV12,
    MFVideoFormat_AYUV,
    MFVideoFormat_RGB555,
    MFVideoFormat_RGB565,
];

/// The video processor's registered type lists (MFTGetInfo).
pub const VP_REGISTERED: [GUID; 21] = [
    MFVideoFormat_IYUV,
    MFVideoFormat_YV12,
    MFVideoFormat_NV12,
    MFVideoFormat_YUY2,
    MFVideoFormat_ARGB32,
    MFVideoFormat_RGB32,
    MFVideoFormat_NV11,
    MFVideoFormat_AYUV,
    MFVideoFormat_UYVY,
    fourcc(b"P208"),
    MFVideoFormat_RGB24,
    MFVideoFormat_RGB555,
    MFVideoFormat_RGB565,
    MFVideoFormat_RGB8,
    MFVideoFormat_I420,
    MFVideoFormat_Y216,
    MFVideoFormat_v410,
    MFVideoFormat_Y41P,
    MFVideoFormat_Y41T,
    MFVideoFormat_Y42T,
    MFVideoFormat_YVYU,
];

/// The layouts the conversion handles.
fn format_of(g: &GUID) -> Option<Format> {
    Some(match *g {
        x if x == MFVideoFormat_NV12 => Format::Nv12,
        x if x == MFVideoFormat_NV11 => Format::Nv11,
        x if x == MFVideoFormat_YV12 => Format::Yv12,
        x if x == MFVideoFormat_I420 || x == MFVideoFormat_IYUV => Format::I420,
        x if x == MFVideoFormat_YUY2 => Format::Yuy2,
        x if x == MFVideoFormat_UYVY => Format::Uyvy,
        x if x == MFVideoFormat_YVYU => Format::Yvyu,
        x if x == MFVideoFormat_AYUV => Format::Ayuv,
        x if x == MFVideoFormat_RGB32 => Format::Rgb32,
        x if x == MFVideoFormat_ARGB32 => Format::Argb32,
        x if x == MFVideoFormat_RGB24 => Format::Rgb24,
        x if x == MFVideoFormat_RGB565 => Format::Rgb565,
        x if x == MFVideoFormat_RGB555 => Format::Rgb555,
        _ => return None,
    })
}

/// A set type, resolved.
#[derive(Clone)]
struct Side {
    ty: IMFMediaType,
    subtype: GUID,
    /// None: a video processor input subtype it enumerates and accepts (as Windows does) but cannot
    /// convert yet (P208, Y216, v410, Y41P, Y41T, Y42T, RGB8, 420O); ProcessInput refuses its samples.
    format: Option<Format>,
    width: u32,
    height: u32,
    /// Bytes per row of the first plane, negative for bottom-up rows.
    stride: i32,
    aperture: Option<color::Rect>,
}

struct State {
    input: Option<Side>,
    output: Option<Side>,
    held: Option<IMFSample>,
    /// VMMATE_MEDIA_VPROC2=1: a conversion of held runs without the lock (one at a time).
    busy: bool,
    /// Counts the times the held input was dropped (flush, type change), so a conversion that
    /// started before one does not drop the input that came after it.
    epoch: u64,
    /// IMFVideoProcessorControl's rectangles (override the apertures), as (x, y, w, h).
    source: Option<color::Rect>,
    destination: Option<color::Rect>,
}

impl State {
    /// Drops the held input (flush, type change, a refused frame).
    fn drop_input(&mut self) {
        self.held = None;
        self.epoch = self.epoch.wrapping_add(1);
    }
}

#[repr(C)]
pub struct Mft {
    vtbl: &'static Vtbl,
    /// IMFVideoProcessorControl (video processor only): a second interface pointer.
    control: &'static ControlVtbl,
    /// IMediaObject and IPropertyStore (colour converter, VMMATE_MEDIA_VPROC2=1 only).
    dmo: &'static IMediaObject_Vtbl,
    store: &'static StoreVtbl,
    /// The non-delegating IUnknown, handed out only when aggregated (VMMATE_MEDIA_VPROC2=1).
    unk: &'static IUnknown_Vtbl,
    /// The controlling IUnknown when aggregated (every face's IUnknown methods go to it), else null.
    outer: *mut c_void,
    refs: AtomicU32,
    kind: Kind,
    attributes: Option<IMFAttributes>,
    output_attributes: Option<IMFAttributes>,
    state: Mutex<State>,
}

type Ptr = *mut Mft;

#[repr(C)]
#[allow(clippy::type_complexity)]
struct Vtbl {
    query_interface: unsafe extern "system" fn(Ptr, *const GUID, *mut *mut c_void) -> HRESULT,
    add_ref: unsafe extern "system" fn(Ptr) -> u32,
    release: unsafe extern "system" fn(Ptr) -> u32,
    get_stream_limits:
        unsafe extern "system" fn(Ptr, *mut u32, *mut u32, *mut u32, *mut u32) -> HRESULT,
    get_stream_count: unsafe extern "system" fn(Ptr, *mut u32, *mut u32) -> HRESULT,
    get_stream_ids: unsafe extern "system" fn(Ptr, u32, *mut u32, u32, *mut u32) -> HRESULT,
    get_input_stream_info:
        unsafe extern "system" fn(Ptr, u32, *mut MFT_INPUT_STREAM_INFO) -> HRESULT,
    get_output_stream_info:
        unsafe extern "system" fn(Ptr, u32, *mut MFT_OUTPUT_STREAM_INFO) -> HRESULT,
    get_attributes: unsafe extern "system" fn(Ptr, *mut *mut c_void) -> HRESULT,
    get_input_stream_attributes: unsafe extern "system" fn(Ptr, u32, *mut *mut c_void) -> HRESULT,
    get_output_stream_attributes: unsafe extern "system" fn(Ptr, u32, *mut *mut c_void) -> HRESULT,
    delete_input_stream: unsafe extern "system" fn(Ptr, u32) -> HRESULT,
    add_input_streams: unsafe extern "system" fn(Ptr, u32, *const u32) -> HRESULT,
    get_input_available_type: unsafe extern "system" fn(Ptr, u32, u32, *mut *mut c_void) -> HRESULT,
    get_output_available_type:
        unsafe extern "system" fn(Ptr, u32, u32, *mut *mut c_void) -> HRESULT,
    set_input_type: unsafe extern "system" fn(Ptr, u32, *mut c_void, u32) -> HRESULT,
    set_output_type: unsafe extern "system" fn(Ptr, u32, *mut c_void, u32) -> HRESULT,
    get_input_current_type: unsafe extern "system" fn(Ptr, u32, *mut *mut c_void) -> HRESULT,
    get_output_current_type: unsafe extern "system" fn(Ptr, u32, *mut *mut c_void) -> HRESULT,
    get_input_status: unsafe extern "system" fn(Ptr, u32, *mut u32) -> HRESULT,
    get_output_status: unsafe extern "system" fn(Ptr, *mut u32) -> HRESULT,
    set_output_bounds: unsafe extern "system" fn(Ptr, i64, i64) -> HRESULT,
    process_event: unsafe extern "system" fn(Ptr, u32, *mut c_void) -> HRESULT,
    process_message: unsafe extern "system" fn(Ptr, MFT_MESSAGE_TYPE, usize) -> HRESULT,
    process_input: unsafe extern "system" fn(Ptr, u32, *mut c_void, u32) -> HRESULT,
    process_output:
        unsafe extern "system" fn(Ptr, u32, u32, *mut MFT_OUTPUT_DATA_BUFFER, *mut u32) -> HRESULT,
}

static VTBL: Vtbl = Vtbl {
    query_interface,
    add_ref,
    release,
    get_stream_limits,
    get_stream_count,
    get_stream_ids,
    get_input_stream_info,
    get_output_stream_info,
    get_attributes,
    get_input_stream_attributes,
    get_output_stream_attributes,
    delete_input_stream,
    add_input_streams,
    get_input_available_type,
    get_output_available_type,
    set_input_type,
    set_output_type,
    get_input_current_type,
    get_output_current_type,
    get_input_status,
    get_output_status,
    set_output_bounds,
    process_event,
    process_message,
    process_input,
    process_output,
};

fn new_attributes() -> windows_core::Result<IMFAttributes> {
    let mut a = None;
    // SAFETY: out-pointer to a local.
    unsafe { MFCreateAttributes(&mut a, 2)? };
    a.ok_or_else(|| E_OUTOFMEMORY.into())
}

/// With VMMATE_MEDIA_VPROC2=1, creates the colour converter or the video processor for its class
/// factory without the native media library (neither makes a native call); `None` for any other
/// class or with the switch off, which leaves the factory's usual order.
///
/// # Safety
/// `out` is writable.
pub unsafe fn create_v2(
    clsid: &GUID,
    outer: *mut c_void,
    iid: &GUID,
    out: *mut *mut c_void,
) -> Option<HRESULT> {
    let kind = if *clsid == CLSID_COLOR_CONVERT_DMO {
        Kind::ColorConverter
    } else if *clsid == CLSID_VideoProcessorMFT {
        Kind::VideoProcessor
    } else {
        return None;
    };
    if !color::vproc2() {
        return None;
    }
    if outer.is_null() {
        // SAFETY: the caller guarantees `out`.
        return Some(unsafe { create(kind, iid, out) });
    }
    // Aggregated (DirectShow's DMO wrapper creates DMOs so): the outer asks for the inner unknown.
    if *iid != IUnknown::IID {
        return Some(CLASS_E_NOAGGREGATION);
    }
    let mut p = std::ptr::null_mut();
    // SAFETY: `p` is writable; the new object is ours alone until `out` is written.
    unsafe {
        let hr = create(kind, &IMFTransform::IID, &mut p);
        if hr.is_err() {
            *out = std::ptr::null_mut();
            return Some(hr);
        }
        let this = p as Ptr;
        (*this).outer = outer;
        *out = &(*this).unk as *const &IUnknown_Vtbl as *mut c_void;
    }
    Some(S_OK)
}

/// Creates a transform of `kind` and returns `iid` on it.
///
/// # Safety
/// `out` is writable.
pub unsafe fn create(kind: Kind, iid: &GUID, out: *mut *mut c_void) -> HRESULT {
    let build = || -> windows_core::Result<Box<Mft>> {
        let (attributes, output_attributes) = if kind == Kind::VideoProcessor {
            let a = new_attributes()?;
            // SAFETY: COM call on a new store.
            unsafe { a.SetUINT32(&MF_SA_D3D11_AWARE, 1)? };
            (Some(a), Some(new_attributes()?))
        } else {
            (None, None)
        };
        Ok(Box::new(Mft {
            vtbl: &VTBL,
            refs: AtomicU32::new(1),
            kind,
            attributes,
            output_attributes,
            control: &CONTROL_VTBL,
            dmo: &DMO_VTBL,
            store: &STORE_VTBL,
            unk: &INNER_VTBL,
            outer: std::ptr::null_mut(),
            state: Mutex::new(State {
                input: None,
                output: None,
                held: None,
                busy: false,
                epoch: 0,
                source: None,
                destination: None,
            }),
        }))
    };
    let obj = match build() {
        Ok(b) => Box::into_raw(b),
        Err(e) => return e.code(),
    };
    // SAFETY: obj is live with one reference, which the QI result replaces.
    unsafe {
        let hr = query_interface(obj, iid, out);
        release(obj);
        hr
    }
}

/// # Safety
/// `this` is a live object.
unsafe fn obj<'a>(this: Ptr) -> &'a Mft {
    unsafe { &*this }
}

/// The object behind a face pointer: p points at the named vtable pointer field of a live Mft.
macro_rules! from_face {
    ($p:expr, $field:ident) => {
        // SAFETY: a live object reached through one of its own faces; the caller's arguments as passed.
        unsafe { &*(($p as *mut u8).sub(std::mem::offset_of!(Mft, $field)) as *const Mft) }
    };
}

fn face_ptr(o: &Mft) -> Ptr {
    o as *const Mft as Ptr
}

/// The controlling unknown's vtable.
///
/// # Safety
/// `outer` is a live COM object.
unsafe fn outer_vtbl<'a>(outer: *mut c_void) -> &'a IUnknown_Vtbl {
    // SAFETY: a COM object's first field is its vtable pointer.
    unsafe { &**(outer as *const *const IUnknown_Vtbl) }
}

unsafe extern "system" fn query_interface(
    this: Ptr,
    iid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    // SAFETY: this is live.
    let outer = unsafe { obj(this) }.outer;
    if !outer.is_null() {
        // SAFETY: an aggregated object's controlling unknown answers for every face.
        return unsafe { (outer_vtbl(outer).QueryInterface)(outer, iid, out) };
    }
    // SAFETY: as passed.
    unsafe { own_query_interface(this, iid, out) }
}

/// QueryInterface on this object's own faces; AddRef through `add_ref` (the controlling unknown's
/// when aggregated).
unsafe fn own_query_interface(this: Ptr, iid: *const GUID, out: *mut *mut c_void) -> HRESULT {
    if out.is_null() || iid.is_null() {
        return E_POINTER;
    }
    // SAFETY: checked pointers; this is live.
    unsafe {
        if *iid == IUnknown::IID || *iid == IMFTransform::IID {
            add_ref(this);
            *out = this as *mut c_void;
            S_OK
        } else if *iid == IMFVideoProcessorControl::IID && obj(this).kind == Kind::VideoProcessor {
            add_ref(this);
            *out = &(*this).control as *const &ControlVtbl as *mut c_void;
            S_OK
        } else if obj(this).kind == Kind::ColorConverter
            && color::vproc2()
            && (*iid == IMediaObject::IID || *iid == IID_IPROPERTY_STORE)
        {
            add_ref(this);
            *out = if *iid == IMediaObject::IID {
                &(*this).dmo as *const &IMediaObject_Vtbl as *mut c_void
            } else {
                &(*this).store as *const &StoreVtbl as *mut c_void
            };
            S_OK
        } else {
            *out = std::ptr::null_mut();
            E_NOINTERFACE
        }
    }
}

unsafe extern "system" fn add_ref(this: Ptr) -> u32 {
    // SAFETY: this is live.
    let outer = unsafe { obj(this) }.outer;
    if !outer.is_null() {
        // SAFETY: an aggregated object's controlling unknown counts for every face.
        return unsafe { (outer_vtbl(outer).AddRef)(outer) };
    }
    unsafe { obj(this) }.refs.fetch_add(1, Ordering::Relaxed) + 1
}

unsafe extern "system" fn release(this: Ptr) -> u32 {
    // SAFETY: this is live.
    let outer = unsafe { obj(this) }.outer;
    if !outer.is_null() {
        // SAFETY: as in add_ref.
        return unsafe { (outer_vtbl(outer).Release)(outer) };
    }
    // SAFETY: as passed.
    unsafe { own_release(this) }
}

/// The non-delegating IUnknown (aggregated objects only): it answers IUnknown with itself and the
/// other faces as `own_query_interface` does, and holds the object's own count.
unsafe extern "system" fn inner_qi(
    this: *mut c_void,
    iid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    if out.is_null() || iid.is_null() {
        return E_POINTER;
    }
    let o = from_face!(this, unk);
    // SAFETY: checked pointers; the faces are fields of the live object.
    unsafe {
        if *iid == IUnknown::IID {
            o.refs.fetch_add(1, Ordering::Relaxed);
            *out = this;
            return S_OK;
        }
        own_query_interface(face_ptr(o), iid, out)
    }
}

unsafe extern "system" fn inner_add(this: *mut c_void) -> u32 {
    from_face!(this, unk).refs.fetch_add(1, Ordering::Relaxed) + 1
}

unsafe extern "system" fn inner_rel(this: *mut c_void) -> u32 {
    let o = from_face!(this, unk);
    // SAFETY: the object's own count.
    unsafe { own_release(face_ptr(o)) }
}

static INNER_VTBL: IUnknown_Vtbl = IUnknown_Vtbl {
    QueryInterface: inner_qi,
    AddRef: inner_add,
    Release: inner_rel,
};

/// Drops one of the object's own references, freeing it with the last.
unsafe fn own_release(this: Ptr) -> u32 {
    let n = unsafe { obj(this) }.refs.fetch_sub(1, Ordering::Release) - 1;
    if n == 0 {
        std::sync::atomic::fence(Ordering::Acquire);
        // SAFETY: the last reference.
        drop(unsafe { Box::from_raw(this) });
    }
    n
}

unsafe extern "system" fn get_stream_limits(
    _: Ptr,
    a: *mut u32,
    b: *mut u32,
    c: *mut u32,
    d: *mut u32,
) -> HRESULT {
    if a.is_null() || b.is_null() || c.is_null() || d.is_null() {
        return E_POINTER;
    }
    // SAFETY: checked pointers.
    unsafe { (*a, *b, *c, *d) = (1, 1, 1, 1) };
    S_OK
}

unsafe extern "system" fn get_stream_count(_: Ptr, i: *mut u32, o: *mut u32) -> HRESULT {
    if i.is_null() || o.is_null() {
        return E_POINTER;
    }
    // SAFETY: checked pointers.
    unsafe { (*i, *o) = (1, 1) };
    S_OK
}

unsafe extern "system" fn get_stream_ids(
    _: Ptr,
    _: u32,
    _: *mut u32,
    _: u32,
    _: *mut u32,
) -> HRESULT {
    E_NOTIMPL
}

fn image_size(s: &Side) -> u32 {
    // SAFETY: plain mfplat call.
    unsafe { MFCalculateImageSize(&s.subtype, s.width, s.height) }.unwrap_or_else(|_| {
        s.format.map_or(0, |f| {
            f.frame_size(s.width as usize, s.height as usize) as u32
        })
    })
}

unsafe extern "system" fn get_input_stream_info(
    this: Ptr,
    id: u32,
    info: *mut MFT_INPUT_STREAM_INFO,
) -> HRESULT {
    if id != 0 {
        return MF_E_INVALIDSTREAMNUMBER;
    }
    if info.is_null() {
        return E_POINTER;
    }
    let o = unsafe { obj(this) };
    let s = o.state.lock().unwrap();
    let v = match (o.kind, &s.input) {
        (Kind::ColorConverter, None) => {
            // SAFETY: checked pointer.
            unsafe { *info = MFT_INPUT_STREAM_INFO::default() };
            return MF_E_TRANSFORM_TYPE_NOT_SET;
        }
        (Kind::ColorConverter, Some(i)) => (image_size(i), 1),
        (Kind::VideoProcessor, None) => (0, 0),
        (Kind::VideoProcessor, Some(i)) => (image_size(i), 0),
    };
    // SAFETY: checked pointer.
    unsafe {
        *info = MFT_INPUT_STREAM_INFO {
            hnsMaxLatency: 0,
            dwFlags: 0,
            cbSize: v.0,
            cbMaxLookahead: 0,
            cbAlignment: v.1,
        }
    };
    S_OK
}

unsafe extern "system" fn get_output_stream_info(
    this: Ptr,
    id: u32,
    info: *mut MFT_OUTPUT_STREAM_INFO,
) -> HRESULT {
    if id != 0 {
        return MF_E_INVALIDSTREAMNUMBER;
    }
    if info.is_null() {
        return E_POINTER;
    }
    let o = unsafe { obj(this) };
    let s = o.state.lock().unwrap();
    let v = match (o.kind, &s.output) {
        (Kind::ColorConverter, None) => {
            // SAFETY: checked pointer.
            unsafe { *info = MFT_OUTPUT_STREAM_INFO::default() };
            return MF_E_TRANSFORM_TYPE_NOT_SET;
        }
        (Kind::ColorConverter, Some(x)) => (image_size(x), 1),
        (Kind::VideoProcessor, None) => (0, 0),
        (Kind::VideoProcessor, Some(x)) => (image_size(x), 0),
    };
    // SAFETY: checked pointer.
    unsafe {
        *info = MFT_OUTPUT_STREAM_INFO {
            dwFlags: 0,
            cbSize: v.0,
            cbAlignment: v.1,
        }
    };
    S_OK
}

unsafe fn give<T: Interface>(i: &Option<T>, out: *mut *mut c_void) -> HRESULT {
    let Some(i) = i else { return E_NOTIMPL };
    if out.is_null() {
        return E_POINTER;
    }
    // SAFETY: out checked; the clone's reference goes to the caller.
    unsafe { *out = i.clone().into_raw() };
    S_OK
}

unsafe extern "system" fn get_attributes(this: Ptr, out: *mut *mut c_void) -> HRESULT {
    unsafe { give(&obj(this).attributes, out) }
}

unsafe extern "system" fn get_input_stream_attributes(
    _: Ptr,
    _: u32,
    _: *mut *mut c_void,
) -> HRESULT {
    E_NOTIMPL
}

unsafe extern "system" fn get_output_stream_attributes(
    this: Ptr,
    id: u32,
    out: *mut *mut c_void,
) -> HRESULT {
    let o = unsafe { obj(this) };
    if o.output_attributes.is_some() && id != 0 {
        return MF_E_INVALIDSTREAMNUMBER;
    }
    unsafe { give(&o.output_attributes, out) }
}

unsafe extern "system" fn delete_input_stream(_: Ptr, _: u32) -> HRESULT {
    E_NOTIMPL
}

unsafe extern "system" fn add_input_streams(_: Ptr, _: u32, _: *const u32) -> HRESULT {
    E_NOTIMPL
}

fn bare_type(subtype: &GUID, independent: bool) -> windows_core::Result<IMFMediaType> {
    let t = types::bare(&MFMediaType_Video, subtype)?;
    if independent {
        // SAFETY: COM calls on the new type.
        unsafe {
            t.SetUINT32(&MF_MT_FIXED_SIZE_SAMPLES, 1)?;
            t.SetUINT32(&MF_MT_ALL_SAMPLES_INDEPENDENT, 1)?;
        }
    }
    Ok(t)
}

unsafe fn give_type(r: windows_core::Result<IMFMediaType>, out: *mut *mut c_void) -> HRESULT {
    match r {
        // SAFETY: out checked by the caller.
        Ok(t) => unsafe {
            *out = t.into_raw();
            S_OK
        },
        Err(e) => e.code(),
    }
}

unsafe extern "system" fn get_input_available_type(
    this: Ptr,
    id: u32,
    index: u32,
    out: *mut *mut c_void,
) -> HRESULT {
    if id != 0 {
        return MF_E_INVALIDSTREAMNUMBER;
    }
    if out.is_null() {
        return E_POINTER;
    }
    let kind = unsafe { obj(this) }.kind;
    let list: &[GUID] = if kind == Kind::ColorConverter {
        &CC_INPUTS
    } else {
        &VP_INPUTS
    };
    match list.get(index as usize) {
        Some(g) => unsafe { give_type(bare_type(g, kind == Kind::ColorConverter), out) },
        None => MF_E_NO_MORE_TYPES,
    }
}

unsafe extern "system" fn get_output_available_type(
    this: Ptr,
    id: u32,
    index: u32,
    out: *mut *mut c_void,
) -> HRESULT {
    if id != 0 {
        return MF_E_INVALIDSTREAMNUMBER;
    }
    if out.is_null() {
        return E_POINTER;
    }
    let o = unsafe { obj(this) };
    match o.kind {
        Kind::ColorConverter => match CC_INPUTS[..16].get(index as usize) {
            Some(g) => unsafe { give_type(bare_type(g, true), out) },
            None => MF_E_NO_MORE_TYPES,
        },
        Kind::VideoProcessor => {
            let s = o.state.lock().unwrap();
            let Some(input) = &s.input else {
                return MF_E_NO_MORE_TYPES;
            };
            if index == 0 {
                return unsafe { give_type(types::copy(&input.ty), out) };
            }
            let Some(g) = VP_OUTPUTS.get(index as usize - 1) else {
                return MF_E_NO_MORE_TYPES;
            };
            let r = bare_type(g, false).and_then(|t| {
                types::set_ratio(&t, &MF_MT_FRAME_SIZE, input.width, input.height)?;
                Ok(t)
            });
            unsafe { give_type(r, out) }
        }
    }
}

/// Validates a type for either side. `passthrough`: an output subtype that may be one the conversion does not
/// have, because it is the current input's (the first available output type is the input type, so it must be
/// settable too; its samples are refused at ProcessInput like the input's).
fn resolve(
    kind: Kind,
    t: &IMFMediaType,
    output: bool,
    passthrough: Option<GUID>,
) -> Result<Side, HRESULT> {
    if types::guid(t, &MF_MT_MAJOR_TYPE) != Some(MFMediaType_Video) {
        return Err(MF_E_INVALIDMEDIATYPE);
    }
    let subtype = types::guid(t, &MF_MT_SUBTYPE).ok_or(MF_E_INVALIDMEDIATYPE)?;
    let format = format_of(&subtype);
    // the video processor takes every input subtype it enumerates (Windows does), converting only
    // the layouts color.rs has; as output only the current input's (the passthrough type), any other
    // subtype is refused
    let exotic = kind == Kind::VideoProcessor
        && VP_INPUTS.contains(&subtype)
        && (!output || passthrough == Some(subtype));
    if format.is_none() && !exotic {
        return Err(MF_E_INVALIDMEDIATYPE);
    }
    // no frame size: MF_E_ATTRIBUTENOTFOUND, as Windows' transforms answer (Wine's test 9839)
    let (width, height) = types::ratio(t, &MF_MT_FRAME_SIZE).ok_or(MF_E_ATTRIBUTENOTFOUND)?;
    if width == 0 || height == 0 {
        return Err(MF_E_INVALIDMEDIATYPE);
    }
    let Some(format) = format else {
        return Ok(Side {
            ty: t.clone(),
            subtype,
            format: None,
            width,
            height,
            stride: types::u32_of(t, &MF_MT_DEFAULT_STRIDE).map_or(0, |v| v as i32),
            aperture: None,
        });
    };
    // Sizes the conversion can take: whole chroma samples, at most 8192 a side (color.rs).
    if !color::geometry_ok(
        format,
        width as usize,
        height as usize,
        format.min_stride(width as usize) as isize,
    ) {
        return Err(MF_E_INVALIDMEDIATYPE);
    }
    let min = format.min_stride(width as usize) as i32;
    let default = if format.is_rgb() && kind == Kind::VideoProcessor {
        -min
    } else {
        min
    };
    // A stride too small for this layout is another layout's (Wine's topology loader copies the
    // upstream type's MF_MT_DEFAULT_STRIDE into the downstream one, e.g. I420's into RGB32's):
    // the layout's default applies instead of refusing the type.
    let stride = types::u32_of(t, &MF_MT_DEFAULT_STRIDE)
        .map(|v| v as i32)
        .filter(|s| s.unsigned_abs() >= min as u32)
        .unwrap_or(default);
    if stride.unsigned_abs() < min as u32 || stride.unsigned_abs() as usize > color::MAX_STRIDE {
        return Err(MF_E_INVALIDMEDIATYPE);
    }
    let aperture = blob_area(t, &MF_MT_MINIMUM_DISPLAY_APERTURE).filter(|a| {
        a.0 + a.2 <= width as usize && a.1 + a.3 <= height as usize && a.2 > 0 && a.3 > 0
    });
    Ok(Side {
        ty: t.clone(),
        subtype,
        format: Some(format),
        width,
        height,
        stride,
        aperture,
    })
}

fn blob_area(t: &IMFMediaType, key: &GUID) -> Option<color::Rect> {
    let mut a = MFVideoArea::default();
    // SAFETY: a buffer of the area's size.
    unsafe {
        let bytes = std::slice::from_raw_parts_mut(
            &mut a as *mut MFVideoArea as *mut u8,
            size_of::<MFVideoArea>(),
        );
        t.GetBlob(key, bytes, None).ok()?;
    }
    let (x, y) = (a.OffsetX.value, a.OffsetY.value);
    if x < 0 || y < 0 || a.Area.cx <= 0 || a.Area.cy <= 0 {
        return None;
    }
    Some((
        x as usize,
        y as usize,
        a.Area.cx as usize,
        a.Area.cy as usize,
    ))
}

/// The type a Get*CurrentType returns: the video processor's as set (Windows), the colour
/// converter's plus the stride it uses.
fn current(kind: Kind, s: &Side) -> windows_core::Result<IMFMediaType> {
    let t = types::copy(&s.ty)?;
    if kind == Kind::VideoProcessor {
        return Ok(t);
    }
    // SAFETY: COM call on the copy.
    unsafe { t.SetUINT32(&MF_MT_DEFAULT_STRIDE, s.stride as u32)? };
    Ok(t)
}

unsafe fn set_type(this: Ptr, id: u32, ty: *mut c_void, flags: u32, output: bool) -> HRESULT {
    if id != 0 {
        return MF_E_INVALIDSTREAMNUMBER;
    }
    let o = unsafe { obj(this) };
    let mut s = o.state.lock().unwrap();
    let test = flags & MFT_SET_TYPE_TEST_ONLY.0 as u32 != 0;
    // SAFETY: a borrowed interface pointer from the caller.
    let Some(t) = (unsafe { IMFMediaType::from_raw_borrowed(&ty) }) else {
        if !test {
            if output {
                s.output = None;
            } else {
                s.input = None;
            }
            s.drop_input();
        }
        return S_OK;
    };
    let passthrough = s
        .input
        .as_ref()
        .filter(|i| output && i.format.is_none())
        .map(|i| i.subtype);
    let side = match resolve(o.kind, t, output, passthrough) {
        Ok(side) => side,
        Err(hr) => return hr,
    };
    if test {
        return S_OK;
    }
    let side = if o.kind == Kind::VideoProcessor {
        side
    } else {
        match types::copy(t) {
            Ok(c) => Side { ty: c, ..side },
            Err(e) => return e.code(),
        }
    };
    if output {
        s.output = Some(side);
    } else {
        s.input = Some(side);
    }
    s.drop_input();
    S_OK
}

unsafe extern "system" fn set_input_type(
    this: Ptr,
    id: u32,
    ty: *mut c_void,
    flags: u32,
) -> HRESULT {
    unsafe { set_type(this, id, ty, flags, false) }
}

unsafe extern "system" fn set_output_type(
    this: Ptr,
    id: u32,
    ty: *mut c_void,
    flags: u32,
) -> HRESULT {
    unsafe { set_type(this, id, ty, flags, true) }
}

unsafe fn current_type(this: Ptr, id: u32, out: *mut *mut c_void, output: bool) -> HRESULT {
    if id != 0 {
        return MF_E_INVALIDSTREAMNUMBER;
    }
    if out.is_null() {
        return E_POINTER;
    }
    let o = unsafe { obj(this) };
    let s = o.state.lock().unwrap();
    match if output { &s.output } else { &s.input } {
        Some(side) => unsafe { give_type(current(o.kind, side), out) },
        None => MF_E_TRANSFORM_TYPE_NOT_SET,
    }
}

unsafe extern "system" fn get_input_current_type(
    this: Ptr,
    id: u32,
    out: *mut *mut c_void,
) -> HRESULT {
    unsafe { current_type(this, id, out, false) }
}

unsafe extern "system" fn get_output_current_type(
    this: Ptr,
    id: u32,
    out: *mut *mut c_void,
) -> HRESULT {
    unsafe { current_type(this, id, out, true) }
}

unsafe extern "system" fn get_input_status(this: Ptr, id: u32, flags: *mut u32) -> HRESULT {
    if id != 0 {
        return MF_E_INVALIDSTREAMNUMBER;
    }
    if flags.is_null() {
        return E_POINTER;
    }
    let s = unsafe { obj(this) }.state.lock().unwrap();
    if s.input.is_none() {
        return MF_E_TRANSFORM_TYPE_NOT_SET;
    }
    // SAFETY: checked pointer.
    unsafe {
        *flags = if s.held.is_some() {
            0
        } else {
            MFT_INPUT_STATUS_ACCEPT_DATA.0 as u32
        }
    };
    S_OK
}

unsafe extern "system" fn get_output_status(this: Ptr, flags: *mut u32) -> HRESULT {
    if flags.is_null() {
        return E_POINTER;
    }
    let s = unsafe { obj(this) }.state.lock().unwrap();
    if s.input.is_none() || s.output.is_none() {
        return MF_E_TRANSFORM_TYPE_NOT_SET;
    }
    // SAFETY: checked pointer.
    unsafe {
        *flags = if s.held.is_some() {
            MFT_OUTPUT_STATUS_SAMPLE_READY.0 as u32
        } else {
            0
        }
    };
    S_OK
}

unsafe extern "system" fn set_output_bounds(_: Ptr, _: i64, _: i64) -> HRESULT {
    E_NOTIMPL
}

unsafe extern "system" fn process_event(_: Ptr, _: u32, _: *mut c_void) -> HRESULT {
    E_NOTIMPL
}

unsafe extern "system" fn process_message(
    this: Ptr,
    msg: MFT_MESSAGE_TYPE,
    param: usize,
) -> HRESULT {
    if msg == MFT_MESSAGE_COMMAND_FLUSH {
        // SAFETY: this is live.
        unsafe { obj(this) }.state.lock().unwrap().drop_input();
    }
    // This processor works in system memory only: a D3D device manager is refused the way
    // Windows' processor refuses one it cannot use (E_NOINTERFACE: no hardware processing),
    // so a D3D-aware caller does not expect texture samples it would not get. Clearing (0) is
    // accepted.
    if msg == MFT_MESSAGE_SET_D3D_MANAGER && param != 0 {
        return E_NOINTERFACE;
    }
    S_OK
}

unsafe extern "system" fn process_input(
    this: Ptr,
    id: u32,
    sample: *mut c_void,
    flags: u32,
) -> HRESULT {
    if id != 0 {
        return MF_E_INVALIDSTREAMNUMBER;
    }
    if flags != 0 {
        return E_INVALIDARG;
    }
    let mut s = unsafe { obj(this) }.state.lock().unwrap();
    if s.input.is_none() || s.output.is_none() {
        return MF_E_TRANSFORM_TYPE_NOT_SET;
    }
    if [&s.input, &s.output]
        .iter()
        .any(|x| x.as_ref().is_some_and(|x| x.format.is_none()))
    {
        return MF_E_INVALIDMEDIATYPE;
    }
    // SAFETY: a borrowed interface pointer from the caller.
    let Some(sample) = (unsafe { IMFSample::from_raw_borrowed(&sample) }) else {
        return E_POINTER;
    };
    if s.held.is_some() {
        return MF_E_NOTACCEPTING;
    }
    s.held = Some(sample.clone());
    S_OK
}

/// A locked buffer: its whole memory (`start`, `len`) and, for a 2D buffer, the first row and
/// its pitch (negative: bottom-up rows, scanline 0 is the top row at the highest address).
pub(super) struct Locked {
    buffer: IMFMediaBuffer,
    two_d: Option<IMF2DBuffer2>,
    start: *mut u8,
    len: usize,
    scanline0: *mut u8,
    pitch: Option<i32>,
}

impl Locked {
    /// Locks `b` (as a 2D buffer when it is one).
    pub(super) unsafe fn new(b: IMFMediaBuffer) -> windows_core::Result<Locked> {
        // SAFETY: COM calls; unlocked in Drop.
        unsafe {
            if let Ok(two_d) = b.cast::<IMF2DBuffer2>() {
                let (mut line, mut pitch, mut start, mut len) =
                    (std::ptr::null_mut(), 0i32, std::ptr::null_mut(), 0u32);
                two_d.Lock2DSize(
                    MF2DBuffer_LockFlags_ReadWrite,
                    &mut line,
                    &mut pitch,
                    &mut start,
                    &mut len,
                )?;
                return Ok(Locked {
                    buffer: b,
                    two_d: Some(two_d),
                    start,
                    len: len as usize,
                    scanline0: line,
                    pitch: Some(pitch),
                });
            }
            let (mut p, mut max) = (std::ptr::null_mut(), 0u32);
            b.Lock(&mut p, Some(&mut max), None)?;
            Ok(Locked {
                buffer: b,
                two_d: None,
                start: p,
                len: max as usize,
                scanline0: p,
                pitch: None,
            })
        }
    }

    /// The frame's memory and stride: a 2D buffer's own pitch, else the type's stride.
    fn frame(&self, side: &Side) -> (*mut u8, usize, isize) {
        self.frame_at(side.stride as isize)
    }

    /// The frame's memory and stride, `stride` when the buffer has no pitch of its own.
    pub(super) fn frame_at(&self, stride: isize) -> (*mut u8, usize, isize) {
        match self.pitch {
            Some(p) if p < 0 => (self.start, self.len, p as isize),
            Some(p) => {
                let off = (self.scanline0 as usize).saturating_sub(self.start as usize);
                (self.scanline0, self.len.saturating_sub(off), p as isize)
            }
            None => (self.start, self.len, stride),
        }
    }
}

impl Drop for Locked {
    fn drop(&mut self) {
        // SAFETY: locked in new().
        unsafe {
            match &self.two_d {
                Some(t) => {
                    let _ = t.Unlock2D();
                }
                None => {
                    let _ = self.buffer.Unlock();
                }
            }
        }
    }
}

unsafe extern "system" fn process_output(
    this: Ptr,
    flags: u32,
    count: u32,
    buffers: *mut MFT_OUTPUT_DATA_BUFFER,
    status: *mut u32,
) -> HRESULT {
    if count != 1 || buffers.is_null() || status.is_null() || flags != 0 {
        return E_INVALIDARG;
    }
    if color::vproc2() {
        // SAFETY: the caller's checked buffer and status word.
        return unsafe { process_output_v2(this, &mut *buffers, &mut *status) };
    }
    // SAFETY: the caller's one buffer and its status word.
    let (buf, status) = unsafe { (&mut *buffers, &mut *status) };
    *status = 0;
    buf.dwStatus = 0;
    let o = unsafe { obj(this) };
    let mut s = o.state.lock().unwrap();
    let (Some(input), Some(output)) = (s.input.clone(), s.output.clone()) else {
        return MF_E_TRANSFORM_TYPE_NOT_SET;
    };
    let (Some(in_format), Some(out_format)) = (input.format, output.format) else {
        s.drop_input();
        return MF_E_INVALIDMEDIATYPE;
    };
    let Some(held) = s.held.clone() else {
        return MF_E_TRANSFORM_NEED_MORE_INPUT;
    };
    let Some(out_sample) = (*buf.pSample).as_ref() else {
        return E_INVALIDARG;
    };
    // SAFETY: COM calls on the samples; both buffers stay locked while converted.
    let hr = unsafe {
        let in_buffer = match held.GetBufferCount() {
            Ok(1) => held.GetBufferByIndex(0),
            Ok(0) => return E_INVALIDARG,
            _ => held.ConvertToContiguousBuffer(),
        };
        let out_buffer = match out_sample.GetBufferCount() {
            Ok(1) => out_sample.GetBufferByIndex(0),
            Ok(0) => return E_INVALIDARG,
            _ => out_sample.ConvertToContiguousBuffer(),
        };
        let (Ok(in_buffer), Ok(out_buffer)) = (in_buffer, out_buffer) else {
            return E_FAIL;
        };
        let (Ok(src), Ok(dst)) = (Locked::new(in_buffer), Locked::new(out_buffer.clone())) else {
            return E_FAIL;
        };
        let ((sp, sl, ss), (dp, dl, ds)) = (src.frame(&input), dst.frame(&output));
        if sp.is_null() || dp.is_null() {
            return E_FAIL;
        }
        let need = out_format.frame_size(output.width as usize, output.height as usize);
        let in_frame = Frame {
            data: std::slice::from_raw_parts(sp, sl),
            format: in_format,
            width: input.width as usize,
            height: input.height as usize,
            stride: ss,
        };
        let mut out_frame = FrameMut {
            data: std::slice::from_raw_parts_mut(dp, dl),
            format: out_format,
            width: output.width as usize,
            height: output.height as usize,
            stride: ds,
        };
        let opts = match o.kind {
            // The colour converter converts the frame as it is (sizes must match).
            Kind::ColorConverter => Options {
                matrix: Matrix::Bt601,
                ..Default::default()
            },
            // The video processor scales the input's visible area onto the output's.
            Kind::VideoProcessor => Options {
                matrix: Matrix::Bt601,
                src_rect: s.source.or(input.aperture),
                dst_rect: s.destination.or(output.aperture),
                bilinear: true,
                ..Default::default()
            },
        };
        let r = if o.kind == Kind::ColorConverter
            && (input.width, input.height) != (output.width, output.height)
        {
            Err(color::ConvertError::Geometry("sizes differ"))
        } else {
            color::convert(&in_frame, &mut out_frame, &opts)
        };
        drop(src);
        drop(dst);
        match r {
            Ok(()) => {
                let _ = out_buffer.SetCurrentLength(need as u32);
                if let Ok(t) = held.GetSampleTime() {
                    let _ = out_sample.SetSampleTime(t);
                }
                if let Ok(d) = held.GetSampleDuration() {
                    let _ = out_sample.SetSampleDuration(d);
                }
                S_OK
            }
            Err(color::ConvertError::BufferTooSmall) => MF_E_BUFFERTOOSMALL,
            Err(_) => E_FAIL,
        }
    };
    if hr != MF_E_BUFFERTOOSMALL {
        s.drop_input();
    }
    hr
}

/// IMFVideoProcessorControl, the second interface of the video processor.
#[repr(C)]
struct ControlVtbl {
    query_interface:
        unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    set_border_color: unsafe extern "system" fn(*mut c_void, *const MFARGB) -> HRESULT,
    set_source_rectangle: unsafe extern "system" fn(*mut c_void, *const RECT) -> HRESULT,
    set_destination_rectangle: unsafe extern "system" fn(*mut c_void, *const RECT) -> HRESULT,
    set_mirror: unsafe extern "system" fn(*mut c_void, MF_VIDEO_PROCESSOR_MIRROR) -> HRESULT,
    set_rotation: unsafe extern "system" fn(*mut c_void, MF_VIDEO_PROCESSOR_ROTATION) -> HRESULT,
    set_constriction_size: unsafe extern "system" fn(*mut c_void, *const SIZE) -> HRESULT,
}

static CONTROL_VTBL: ControlVtbl = ControlVtbl {
    query_interface: c_query_interface,
    add_ref: c_add_ref,
    release: c_release,
    set_border_color: c_set_border_color,
    set_source_rectangle: c_set_source_rectangle,
    set_destination_rectangle: c_set_destination_rectangle,
    set_mirror: c_set_mirror,
    set_rotation: c_set_rotation,
    set_constriction_size: c_set_constriction_size,
};

/// The object behind the IMFVideoProcessorControl pointer (it points at `Mft::control`).
fn from_control(this: *mut c_void) -> Ptr {
    (this as usize - std::mem::offset_of!(Mft, control)) as Ptr
}

unsafe extern "system" fn c_query_interface(
    this: *mut c_void,
    iid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    unsafe { query_interface(from_control(this), iid, out) }
}

unsafe extern "system" fn c_add_ref(this: *mut c_void) -> u32 {
    unsafe { add_ref(from_control(this)) }
}

unsafe extern "system" fn c_release(this: *mut c_void) -> u32 {
    unsafe { release(from_control(this)) }
}

unsafe extern "system" fn c_set_border_color(_: *mut c_void, _: *const MFARGB) -> HRESULT {
    S_OK // the destination outside its rectangle is left as it is
}

/// A RECT as (x, y, w, h); None for null or an empty or negative rectangle (clears it).
fn rect(r: *const RECT) -> Option<color::Rect> {
    // SAFETY: the caller's RECT or null.
    let r = unsafe { r.as_ref() }?;
    if r.left < 0 || r.top < 0 || r.right <= r.left || r.bottom <= r.top {
        return None;
    }
    Some((
        r.left as usize,
        r.top as usize,
        (r.right - r.left) as usize,
        (r.bottom - r.top) as usize,
    ))
}

unsafe extern "system" fn c_set_source_rectangle(this: *mut c_void, r: *const RECT) -> HRESULT {
    let o = unsafe { obj(from_control(this)) };
    o.state.lock().unwrap().source = rect(r);
    S_OK
}

unsafe extern "system" fn c_set_destination_rectangle(
    this: *mut c_void,
    r: *const RECT,
) -> HRESULT {
    let o = unsafe { obj(from_control(this)) };
    o.state.lock().unwrap().destination = rect(r);
    S_OK
}

unsafe extern "system" fn c_set_mirror(_: *mut c_void, m: MF_VIDEO_PROCESSOR_MIRROR) -> HRESULT {
    if m == MIRROR_NONE { S_OK } else { E_NOTIMPL }
}

unsafe extern "system" fn c_set_rotation(
    _: *mut c_void,
    r: MF_VIDEO_PROCESSOR_ROTATION,
) -> HRESULT {
    if r == ROTATION_NONE { S_OK } else { E_NOTIMPL }
}

unsafe extern "system" fn c_set_constriction_size(_: *mut c_void, _: *const SIZE) -> HRESULT {
    S_OK
}

// ---- VMMATE_MEDIA_VPROC2=1: conversion without the lock held, the
// colour converter's DMO face and IPropertyStore ----

const IID_IPROPERTY_STORE: GUID = GUID::from_u128(0x886d8eeb_8cf2_4446_8d02_cdba1dbdcf99);
/// FORMAT_VideoInfo (VIDEOINFOHEADER), the DMO face's format block.
const FORMAT_VIDEO_INFO: GUID = GUID::from_u128(0x05589f80_c356_11ce_bf01_00aa0055595a);
/// The DirectShow RGB subtypes the DMO face speaks (MEDIASUBTYPE_RGB*) and the Media Foundation
/// ones of the same layouts.
const DMO_RGB: [(GUID, GUID); 5] = [
    (
        GUID::from_u128(0xe436eb7e_524f_11ce_9f53_0020af0ba770),
        MFVideoFormat_RGB32,
    ),
    (
        GUID::from_u128(0xe436eb7d_524f_11ce_9f53_0020af0ba770),
        MFVideoFormat_RGB24,
    ),
    (
        GUID::from_u128(0xe436eb7b_524f_11ce_9f53_0020af0ba770),
        MFVideoFormat_RGB565,
    ),
    (
        GUID::from_u128(0xe436eb7c_524f_11ce_9f53_0020af0ba770),
        MFVideoFormat_RGB555,
    ),
    (MEDIASUBTYPE_RGB8, MFVideoFormat_RGB8),
];

fn dmo_subtype(mf: &GUID) -> GUID {
    DMO_RGB
        .iter()
        .find(|(_, m)| m == mf)
        .map_or(*mf, |(d, _)| *d)
}

fn mf_subtype(dmo: &GUID) -> GUID {
    DMO_RGB
        .iter()
        .find(|(d, _)| d == dmo)
        .map_or(*dmo, |(_, m)| *m)
}

impl Mft {
    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// The matrix and range of a conversion: the YUV side's MF_MT_YUV_MATRIX (BT.709 or SMPTE 240M:
/// BT.709; else BT.601) and MF_MT_VIDEO_NOMINAL_RANGE (0-255: full; else limited).
fn matrix_of(input: &Side, output: &Side) -> (Matrix, bool) {
    let yuv = if input.format.is_some_and(|f| !f.is_rgb()) {
        input
    } else {
        output
    };
    let matrix = match types::u32_of(&yuv.ty, &MF_MT_YUV_MATRIX) {
        Some(m)
            if m == MFVideoTransferMatrix_BT709.0 as u32
                || m == MFVideoTransferMatrix_SMPTE240M.0 as u32 =>
        {
            Matrix::Bt709
        }
        _ => Matrix::Bt601,
    };
    let full =
        types::u32_of(&yuv.ty, &MF_MT_VIDEO_NOMINAL_RANGE) == Some(MFNominalRange_0_255.0 as u32);
    (matrix, !full)
}

/// What one conversion needs, taken from the state under the lock and used without it (the
/// samples' and buffers' methods may be the application's own).
struct Job {
    kind: Kind,
    input: Side,
    output: Side,
    held: IMFSample,
    epoch: u64,
    opts: Options,
}

fn take_job(o: &Mft) -> Result<Job, HRESULT> {
    let mut s = o.lock();
    let (Some(input), Some(output)) = (s.input.clone(), s.output.clone()) else {
        return Err(MF_E_TRANSFORM_TYPE_NOT_SET);
    };
    if input.format.is_none() || output.format.is_none() {
        s.drop_input();
        return Err(MF_E_INVALIDMEDIATYPE);
    }
    // A conversion already running holds the input: this caller has nothing to take.
    if s.busy {
        return Err(MF_E_TRANSFORM_NEED_MORE_INPUT);
    }
    let Some(held) = s.held.clone() else {
        return Err(MF_E_TRANSFORM_NEED_MORE_INPUT);
    };
    s.busy = true;
    let epoch = s.epoch;
    let (source, destination) = (s.source, s.destination);
    // matrix_of reads the types, which may be the application's own objects: not under the lock
    drop(s);
    let (matrix, limited) = matrix_of(&input, &output);
    let opts = match o.kind {
        Kind::ColorConverter => Options {
            matrix,
            limited,
            ..Default::default()
        },
        // Equal frames with equal apertures (and no rectangles set) map one onto the other: the
        // whole frame converts, as Windows' copies it (transform.c:9407, test 10 with 2D buffers).
        Kind::VideoProcessor
            if source.is_none()
                && destination.is_none()
                && input.aperture == output.aperture
                && (input.width, input.height) == (output.width, output.height) =>
        {
            Options {
                matrix,
                limited,
                bilinear: true,
                ..Default::default()
            }
        }
        Kind::VideoProcessor => Options {
            matrix,
            limited,
            src_rect: source.or(input.aperture),
            dst_rect: destination.or(output.aperture),
            bilinear: true,
        },
    };
    Ok(Job {
        kind: o.kind,
        input,
        output,
        held,
        epoch,
        opts,
    })
}

/// Ends a conversion. consumed: its input is used up (converted, or a frame the conversion
/// refuses), so it is dropped unless a flush or type change already dropped it meanwhile; otherwise
/// (the caller's buffer was unusable or too small) it stays held for the next call.
fn finish_job(o: &Mft, job: &Job, consumed: bool) {
    let mut s = o.lock();
    s.busy = false;
    if consumed && s.epoch == job.epoch {
        s.drop_input();
    }
}

/// Converts the frame at the source region into the destination region ((memory, bytes,
/// stride) each). When the two overlap (one buffer in both samples) the source is copied first.
///
/// # Safety
/// Both regions are live and locked for the call.
unsafe fn convert_mem(
    job: &Job,
    (sp, sl, ss): (*mut u8, usize, isize),
    (dp, dl, ds): (*mut u8, usize, isize),
) -> Result<(), color::ConvertError> {
    let (Some(in_format), Some(out_format)) = (job.input.format, job.output.format) else {
        return Err(color::ConvertError::Geometry("type"));
    };
    if job.kind == Kind::ColorConverter
        && (job.input.width, job.input.height) != (job.output.width, job.output.height)
    {
        // the colour converter converts the frame as it is (sizes must match)
        return Err(color::ConvertError::Geometry("sizes differ"));
    }
    let (a, b) = (sp as usize, dp as usize);
    let overlap = a < b.saturating_add(dl) && b < a.saturating_add(sl);
    let copy;
    let data = if overlap {
        // SAFETY: per the contract; the copy is taken before the destination is borrowed.
        copy = unsafe { std::slice::from_raw_parts(sp, sl) }.to_vec();
        &copy[..]
    } else {
        // SAFETY: per the contract; the regions do not overlap.
        unsafe { std::slice::from_raw_parts(sp, sl) }
    };
    let in_frame = Frame {
        data,
        format: in_format,
        width: job.input.width as usize,
        height: job.input.height as usize,
        stride: ss,
    };
    let mut out_frame = FrameMut {
        // SAFETY: per the contract; no other reference to it is live (the source was copied
        // when it overlaps).
        data: unsafe { std::slice::from_raw_parts_mut(dp, dl) },
        format: out_format,
        width: job.output.width as usize,
        height: job.output.height as usize,
        stride: ds,
    };
    let t = profile::start();
    let r = color::convert_v2(&in_frame, &mut out_frame, &job.opts);
    profile::stop(t);
    r
}

/// VMMATE_MEDIA_PROFILE=1: frames converted and the mean conversion time, on stderr every 600
/// frames. No clock read when it is off.
mod profile {
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Instant;

    fn on() -> bool {
        static P: OnceLock<bool> = OnceLock::new();
        *P.get_or_init(|| std::env::var_os("VMMATE_MEDIA_PROFILE").is_some_and(|v| v != "0"))
    }

    static FRAMES: AtomicU64 = AtomicU64::new(0);
    static NANOS: AtomicU64 = AtomicU64::new(0);

    pub fn start() -> Option<Instant> {
        on().then(Instant::now)
    }

    pub fn stop(t: Option<Instant>) {
        let Some(t) = t else { return };
        let ns = NANOS.fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
        let n = FRAMES.fetch_add(1, Ordering::Relaxed) + 1;
        if n.is_multiple_of(600) {
            eprintln!("vmmate-media vproc: frames={n} mean_us={}", ns / n / 1000);
        }
    }
}

/// IMFTransform::ProcessOutput under VMMATE_MEDIA_VPROC2=1: the state's lock is not held
/// across the samples' and buffers' calls.
unsafe fn process_output_v2(
    this: Ptr,
    buf: &mut MFT_OUTPUT_DATA_BUFFER,
    status: &mut u32,
) -> HRESULT {
    *status = 0;
    buf.dwStatus = 0;
    // SAFETY: a live object reached through one of its own faces; the caller's arguments as passed.
    let o = unsafe { obj(this) };
    let job = match take_job(o) {
        Ok(j) => j,
        Err(hr) => return hr,
    };
    // SAFETY: the caller's arguments as passed.
    let (hr, consumed) = unsafe { output_v2(&job, buf) };
    finish_job(o, &job, consumed);
    hr
}

/// The conversion of a taken job into the caller's sample: the result and whether the input is
/// used up. The caller's sample or buffer being unusable or too small keeps the input; a frame the
/// conversion refuses drops it (it would be refused again).
///
/// # Safety
/// `buf` is the caller's live output description.
unsafe fn output_v2(job: &Job, buf: &mut MFT_OUTPUT_DATA_BUFFER) -> (HRESULT, bool) {
    let Some(out_sample) = (*buf.pSample).clone() else {
        return (E_INVALIDARG, false);
    };
    let held = &job.held;
    let buffer = |s: &IMFSample| -> windows_core::Result<IMFMediaBuffer> {
        // SAFETY: COM calls on the sample.
        unsafe {
            match s.GetBufferCount() {
                Ok(1) => s.GetBufferByIndex(0),
                Ok(0) => Err(E_INVALIDARG.into()),
                _ => s.ConvertToContiguousBuffer(),
            }
        }
    };
    let (in_buffer, out_buffer) = match (buffer(held), buffer(&out_sample)) {
        (Ok(a), Ok(b)) => (a, b),
        (Err(e), _) | (_, Err(e)) if e.code() == E_INVALIDARG => return (E_INVALIDARG, false),
        _ => return (E_FAIL, false),
    };
    // SAFETY: both buffers stay locked while converted (Locked unlocks on drop).
    let r = unsafe {
        let (Ok(src), Ok(dst)) = (Locked::new(in_buffer), Locked::new(out_buffer.clone())) else {
            return (E_FAIL, false);
        };
        let (s, d) = (src.frame(&job.input), dst.frame(&job.output));
        if s.0.is_null() || d.0.is_null() {
            return (E_FAIL, false);
        }
        convert_mem(job, s, d)
    };
    match r {
        Ok(()) => {
            let need = job.output.format.map_or(0, |f| {
                f.frame_size(job.output.width as usize, job.output.height as usize)
            });
            // SAFETY: COM calls on the samples and the output buffer.
            unsafe {
                let _ = out_buffer.SetCurrentLength(need as u32);
                if let Ok(t) = held.GetSampleTime() {
                    let _ = out_sample.SetSampleTime(t);
                }
                if let Ok(d) = held.GetSampleDuration() {
                    let _ = out_sample.SetSampleDuration(d);
                }
            }
            (S_OK, true)
        }
        Err(color::ConvertError::BufferTooSmall) => (MF_E_BUFFERTOOSMALL, false),
        Err(_) => (E_FAIL, true),
    }
}

// ---- IMediaObject (the colour converter's DMO face) ----

unsafe extern "system" fn dmo_qi(
    this: *mut c_void,
    iid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    let o = from_face!(this, dmo);
    // SAFETY: a live object reached through one of its own faces; the caller's arguments as passed.
    unsafe { query_interface(face_ptr(o), iid, out) }
}

unsafe extern "system" fn dmo_add(this: *mut c_void) -> u32 {
    let o = from_face!(this, dmo);
    // SAFETY: a live object reached through one of its own faces; the caller's arguments as passed.
    unsafe { add_ref(face_ptr(o)) }
}

unsafe extern "system" fn dmo_rel(this: *mut c_void) -> u32 {
    let o = from_face!(this, dmo);
    // SAFETY: a live object reached through one of its own faces; the caller's arguments as passed.
    unsafe { release(face_ptr(o)) }
}

unsafe extern "system" fn dmo_count(_: *mut c_void, i: *mut u32, o: *mut u32) -> HRESULT {
    if i.is_null() || o.is_null() {
        return E_POINTER;
    }
    // SAFETY: checked pointers.
    unsafe { (*i, *o) = (1, 1) };
    S_OK
}

unsafe extern "system" fn dmo_in_info(_: *mut c_void, idx: u32, flags: *mut u32) -> HRESULT {
    if idx != 0 {
        return DMO_E_INVALIDSTREAMINDEX;
    }
    if flags.is_null() {
        return E_POINTER;
    }
    // SAFETY: checked pointer.
    unsafe {
        *flags = (DMO_INPUT_STREAMF_WHOLE_SAMPLES.0
            | DMO_INPUT_STREAMF_SINGLE_SAMPLE_PER_BUFFER.0
            | DMO_INPUT_STREAMF_FIXED_SAMPLE_SIZE.0) as u32
    };
    S_OK
}

unsafe extern "system" fn dmo_out_info(_: *mut c_void, idx: u32, flags: *mut u32) -> HRESULT {
    if idx != 0 {
        return DMO_E_INVALIDSTREAMINDEX;
    }
    if flags.is_null() {
        return E_POINTER;
    }
    // SAFETY: checked pointer.
    unsafe {
        *flags = (DMO_OUTPUT_STREAMF_WHOLE_SAMPLES.0
            | DMO_OUTPUT_STREAMF_SINGLE_SAMPLE_PER_BUFFER.0
            | DMO_OUTPUT_STREAMF_FIXED_SAMPLE_SIZE.0) as u32
    };
    S_OK
}

/// Writes a bare available type (major and subtype only) of the DMO face.
unsafe fn dmo_available(list: &[GUID], index: u32, mt: *mut DMO_MEDIA_TYPE) -> HRESULT {
    let Some(g) = list.get(index as usize) else {
        return DMO_E_NO_MORE_ITEMS;
    };
    if mt.is_null() {
        return S_OK;
    }
    let t = DMO_MEDIA_TYPE {
        majortype: MEDIATYPE_Video,
        subtype: dmo_subtype(g),
        bFixedSizeSamples: true.into(),
        bTemporalCompression: false.into(),
        lSampleSize: 0,
        formattype: GUID::zeroed(),
        pUnk: std::mem::ManuallyDrop::new(None),
        cbFormat: 0,
        pbFormat: std::ptr::null_mut(),
    };
    // SAFETY: the caller's structure; whatever it held is the caller's to have freed.
    unsafe { std::ptr::write(mt, t) };
    S_OK
}

unsafe extern "system" fn dmo_in_type(
    _: *mut c_void,
    idx: u32,
    index: u32,
    mt: *mut DMO_MEDIA_TYPE,
) -> HRESULT {
    if idx != 0 {
        return DMO_E_INVALIDSTREAMINDEX;
    }
    // SAFETY: a live object reached through one of its own faces; the caller's arguments as passed.
    unsafe { dmo_available(&CC_INPUTS, index, mt) }
}

unsafe extern "system" fn dmo_out_type(
    _: *mut c_void,
    idx: u32,
    index: u32,
    mt: *mut DMO_MEDIA_TYPE,
) -> HRESULT {
    if idx != 0 {
        return DMO_E_INVALIDSTREAMINDEX;
    }
    // SAFETY: a live object reached through one of its own faces; the caller's arguments as passed.
    unsafe { dmo_available(&CC_INPUTS[..16], index, mt) }
}

/// A Media Foundation type from a DMO type (VIDEOINFOHEADER, DirectShow RGB subtypes): None when
/// it is not a video type mfplat can read.
///
/// # Safety
/// mt points to a DMO_MEDIA_TYPE whose format block holds cbFormat bytes.
unsafe fn mf_from_dmo(mt: *const DMO_MEDIA_TYPE) -> Option<IMFMediaType> {
    // SAFETY: per the contract; DMO_MEDIA_TYPE and AM_MEDIA_TYPE share their layout.
    unsafe {
        let m = &*mt;
        if m.majortype != MEDIATYPE_Video
            || m.formattype != FORMAT_VIDEO_INFO
            || m.cbFormat < 88
            || m.pbFormat.is_null()
        {
            return None;
        }
        let t = MFCreateMediaType().ok()?;
        MFInitMediaTypeFromAMMediaType(&t, mt as *const AM_MEDIA_TYPE).ok()?;
        t.SetGUID(&MF_MT_SUBTYPE, &mf_subtype(&m.subtype)).ok()?;
        // BITMAPINFOHEADER at 48: biWidth 52, biHeight 56, biBitCount 62, biCompression 64. An RGB
        // DIB (BI_RGB, BI_BITFIELDS) is bottom-up when biHeight > 0, its rows DWORD-aligned; YUV
        // frames are top-down whatever the sign.
        let f = m.pbFormat;
        let width = (f.add(52) as *const i32).read_unaligned();
        let height = (f.add(56) as *const i32).read_unaligned();
        let bits = (f.add(62) as *const u16).read_unaligned();
        let compression = (f.add(64) as *const u32).read_unaligned();
        if matches!(compression, 0 | 3) && width > 0 {
            let row = ((width as u64 * bits as u64).div_ceil(32) * 4) as i64;
            let stride = if height > 0 { -row } else { row };
            t.SetUINT32(&MF_MT_DEFAULT_STRIDE, i32::try_from(stride).ok()? as u32)
                .ok()?;
        }
        Some(t)
    }
}

unsafe fn dmo_set(
    this: *mut c_void,
    idx: u32,
    mt: *const DMO_MEDIA_TYPE,
    flags: u32,
    output: bool,
) -> HRESULT {
    if idx != 0 {
        return DMO_E_INVALIDSTREAMINDEX;
    }
    let o = from_face!(this, dmo);
    if flags & DMO_SET_TYPEF_CLEAR.0 as u32 != 0 {
        let mut s = o.lock();
        if output {
            s.output = None;
        } else {
            s.input = None;
        }
        s.drop_input();
        return S_OK;
    }
    if mt.is_null() {
        return E_POINTER;
    }
    // SAFETY: a live object reached through one of its own faces; the caller's arguments as passed.
    let Some(t) = (unsafe { mf_from_dmo(mt) }) else {
        return DMO_E_TYPE_NOT_ACCEPTED;
    };
    let mft_flags = if flags & DMO_SET_TYPEF_TEST_ONLY.0 as u32 != 0 {
        MFT_SET_TYPE_TEST_ONLY.0 as u32
    } else {
        0
    };
    // SAFETY: a live object reached through one of its own faces; the caller's arguments as passed.
    match unsafe { set_type(face_ptr(o), 0, t.as_raw(), mft_flags, output) } {
        S_OK => S_OK,
        _ => DMO_E_TYPE_NOT_ACCEPTED,
    }
}

unsafe extern "system" fn dmo_set_in(
    this: *mut c_void,
    idx: u32,
    mt: *const DMO_MEDIA_TYPE,
    flags: u32,
) -> HRESULT {
    // SAFETY: a live object reached through one of its own faces; the caller's arguments as passed.
    unsafe { dmo_set(this, idx, mt, flags, false) }
}

unsafe extern "system" fn dmo_set_out(
    this: *mut c_void,
    idx: u32,
    mt: *const DMO_MEDIA_TYPE,
    flags: u32,
) -> HRESULT {
    // SAFETY: a live object reached through one of its own faces; the caller's arguments as passed.
    unsafe { dmo_set(this, idx, mt, flags, true) }
}

unsafe fn dmo_current(
    this: *mut c_void,
    idx: u32,
    mt: *mut DMO_MEDIA_TYPE,
    output: bool,
) -> HRESULT {
    if idx != 0 {
        return DMO_E_INVALIDSTREAMINDEX;
    }
    if mt.is_null() {
        return E_POINTER;
    }
    let o = from_face!(this, dmo);
    let side = {
        let s = o.lock();
        if output {
            s.output.clone()
        } else {
            s.input.clone()
        }
    };
    let Some(side) = side else {
        return DMO_E_TYPE_NOT_SET;
    };
    let t = match current(o.kind, &side) {
        Ok(t) => t,
        Err(e) => return e.code(),
    };
    // SAFETY: mfplat fills the caller's structure (format block from CoTaskMemAlloc, as
    // MoFreeMediaType expects); DMO_MEDIA_TYPE and AM_MEDIA_TYPE share their layout.
    unsafe {
        if let Err(e) =
            MFInitAMMediaTypeFromMFMediaType(&t, FORMAT_VIDEO_INFO, mt as *mut AM_MEDIA_TYPE)
        {
            return e.code();
        }
        (*mt).subtype = dmo_subtype(&(*mt).subtype);
    }
    S_OK
}

unsafe extern "system" fn dmo_in_current(
    this: *mut c_void,
    idx: u32,
    mt: *mut DMO_MEDIA_TYPE,
) -> HRESULT {
    // SAFETY: a live object reached through one of its own faces; the caller's arguments as passed.
    unsafe { dmo_current(this, idx, mt, false) }
}

unsafe extern "system" fn dmo_out_current(
    this: *mut c_void,
    idx: u32,
    mt: *mut DMO_MEDIA_TYPE,
) -> HRESULT {
    // SAFETY: a live object reached through one of its own faces; the caller's arguments as passed.
    unsafe { dmo_current(this, idx, mt, true) }
}

unsafe extern "system" fn dmo_in_size(
    this: *mut c_void,
    idx: u32,
    size: *mut u32,
    lookahead: *mut u32,
    align: *mut u32,
) -> HRESULT {
    if idx != 0 {
        return DMO_E_INVALIDSTREAMINDEX;
    }
    if size.is_null() || lookahead.is_null() || align.is_null() {
        return E_POINTER;
    }
    let Some(i) = from_face!(this, dmo).lock().input.clone() else {
        return DMO_E_TYPE_NOT_SET;
    };
    // SAFETY: checked pointers.
    unsafe { (*size, *lookahead, *align) = (image_size(&i), 0, 1) };
    S_OK
}

unsafe extern "system" fn dmo_out_size(
    this: *mut c_void,
    idx: u32,
    size: *mut u32,
    align: *mut u32,
) -> HRESULT {
    if idx != 0 {
        return DMO_E_INVALIDSTREAMINDEX;
    }
    if size.is_null() || align.is_null() {
        return E_POINTER;
    }
    let Some(x) = from_face!(this, dmo).lock().output.clone() else {
        return DMO_E_TYPE_NOT_SET;
    };
    // SAFETY: checked pointers.
    unsafe { (*size, *align) = (image_size(&x), 1) };
    S_OK
}

unsafe extern "system" fn dmo_get_latency(_: *mut c_void, idx: u32, latency: *mut i64) -> HRESULT {
    if idx != 0 {
        return DMO_E_INVALIDSTREAMINDEX;
    }
    if latency.is_null() {
        return E_POINTER;
    }
    // SAFETY: checked pointer.
    unsafe { *latency = 0 };
    S_OK
}

unsafe extern "system" fn dmo_set_latency(_: *mut c_void, _: u32, _: i64) -> HRESULT {
    E_NOTIMPL
}

unsafe extern "system" fn dmo_flush(this: *mut c_void) -> HRESULT {
    from_face!(this, dmo).lock().drop_input();
    S_OK
}

unsafe extern "system" fn dmo_discontinuity(this: *mut c_void, idx: u32) -> HRESULT {
    if idx != 0 {
        return DMO_E_INVALIDSTREAMINDEX;
    }
    if from_face!(this, dmo).lock().input.is_none() {
        return DMO_E_TYPE_NOT_SET;
    }
    S_OK
}

unsafe extern "system" fn dmo_resources(_: *mut c_void) -> HRESULT {
    S_OK
}

unsafe extern "system" fn dmo_in_status(this: *mut c_void, idx: u32, flags: *mut u32) -> HRESULT {
    if idx != 0 {
        return DMO_E_INVALIDSTREAMINDEX;
    }
    if flags.is_null() {
        return E_POINTER;
    }
    let s = from_face!(this, dmo).lock();
    if s.input.is_none() {
        return DMO_E_TYPE_NOT_SET;
    }
    // SAFETY: checked pointer.
    unsafe {
        *flags = if s.held.is_some() {
            0
        } else {
            DMO_INPUT_STATUSF_ACCEPT_DATA.0 as u32
        }
    };
    S_OK
}

unsafe extern "system" fn dmo_process_input(
    this: *mut c_void,
    idx: u32,
    buffer: *mut c_void,
    flags: u32,
    time: i64,
    length: i64,
) -> HRESULT {
    if idx != 0 {
        return DMO_E_INVALIDSTREAMINDEX;
    }
    // SAFETY: a borrowed interface pointer from the caller.
    let Some(buffer) = (unsafe { IMediaBuffer::from_raw_borrowed(&buffer) }) else {
        return E_POINTER;
    };
    let o = from_face!(this, dmo);
    let input = {
        let s = o.lock();
        let (Some(input), Some(_)) = (s.input.clone(), s.output.as_ref()) else {
            return DMO_E_TYPE_NOT_SET;
        };
        if s.held.is_some() {
            return DMO_E_NOTACCEPTING;
        }
        input
    };
    // At most one frame of the input type is copied (what GetInputSizeInfo reports).
    let cap = image_size(&input) as usize;
    // The caller's buffer is copied into a sample without our lock held.
    // SAFETY: COM calls with out-pointers to locals; the bytes are copied before returning.
    let sample = unsafe {
        let (mut p, mut n) = (std::ptr::null_mut(), 0u32);
        if let Err(e) = buffer.GetBufferAndLength(Some(&mut p), Some(&mut n)) {
            return e.code();
        }
        if p.is_null() || n == 0 || cap == 0 {
            return E_INVALIDARG;
        }
        let n = n.min(cap as u32);
        let build = || -> windows_core::Result<IMFSample> {
            let b = MFCreateMemoryBuffer(n)?;
            let (mut d, mut max) = (std::ptr::null_mut(), 0u32);
            b.Lock(&mut d, Some(&mut max), None)?;
            if d.is_null() || max < n {
                let _ = b.Unlock();
                return Err(E_OUTOFMEMORY.into());
            }
            std::ptr::copy_nonoverlapping(p, d, n as usize);
            b.Unlock()?;
            b.SetCurrentLength(n)?;
            let s = MFCreateSample()?;
            s.AddBuffer(&b)?;
            if flags & DMO_INPUT_DATA_BUFFERF_TIME.0 as u32 != 0 {
                s.SetSampleTime(time)?;
            }
            if flags & DMO_INPUT_DATA_BUFFERF_TIMELENGTH.0 as u32 != 0 {
                s.SetSampleDuration(length)?;
            }
            Ok(s)
        };
        match build() {
            Ok(s) => s,
            Err(e) => return e.code(),
        }
    };
    let mut s = o.lock();
    if s.input.is_none() || s.output.is_none() {
        return DMO_E_TYPE_NOT_SET;
    }
    if s.held.is_some() {
        return DMO_E_NOTACCEPTING;
    }
    s.held = Some(sample);
    S_OK
}

unsafe extern "system" fn dmo_process_output(
    this: *mut c_void,
    _flags: u32,
    count: u32,
    buffers: *mut DMO_OUTPUT_DATA_BUFFER,
    status: *mut u32,
) -> HRESULT {
    if count != 1 {
        return E_INVALIDARG;
    }
    if buffers.is_null() || status.is_null() {
        return E_POINTER;
    }
    // SAFETY: the caller's one buffer description and status word.
    let (b, status) = unsafe { (&mut *buffers, &mut *status) };
    *status = 0;
    b.dwStatus = 0;
    let o = from_face!(this, dmo);
    let job = match take_job(o) {
        Ok(j) => j,
        Err(hr) if hr == MF_E_TRANSFORM_NEED_MORE_INPUT => return S_FALSE,
        Err(hr) if hr == MF_E_TRANSFORM_TYPE_NOT_SET => return DMO_E_TYPE_NOT_SET,
        Err(hr) => return hr,
    };
    // SAFETY: the caller's arguments as passed.
    let (hr, consumed) = unsafe { dmo_output(&job, b) };
    finish_job(o, &job, consumed);
    hr
}

/// The DMO face's conversion of a taken job into the caller's buffer, kept or dropped as
/// `output_v2` does.
///
/// # Safety
/// `b` is the caller's live output description.
unsafe fn dmo_output(job: &Job, b: &mut DMO_OUTPUT_DATA_BUFFER) -> (HRESULT, bool) {
    let Some(buffer) = (*b.pBuffer).clone() else {
        b.dwStatus = DMO_OUTPUT_DATA_BUFFERF_INCOMPLETE.0 as u32;
        return (S_FALSE, false);
    };
    let need = job.output.format.map_or(0, |f| {
        f.frame_size(job.output.width as usize, job.output.height as usize)
    });
    // SAFETY: COM calls on the caller's buffer and the held sample's; the source stays locked
    // while converted.
    let r = unsafe {
        let (mut p, mut cur) = (std::ptr::null_mut(), 0u32);
        let Ok(max) = buffer.GetMaxLength() else {
            return (E_FAIL, false);
        };
        if let Err(e) = buffer.GetBufferAndLength(Some(&mut p), Some(&mut cur)) {
            return (e.code(), false);
        }
        if p.is_null() || (max as usize) < need {
            return (E_INVALIDARG, false);
        }
        let Ok(in_buffer) = job.held.ConvertToContiguousBuffer() else {
            return (E_FAIL, false);
        };
        let Ok(src) = Locked::new(in_buffer) else {
            return (E_FAIL, false);
        };
        let s = src.frame(&job.input);
        if s.0.is_null() {
            return (E_FAIL, false);
        }
        let r = convert_mem(job, s, (p, max as usize, job.output.stride as isize));
        drop(src);
        if r.is_ok() {
            let _ = buffer.SetLength(need as u32);
        }
        r
    };
    match r {
        Ok(()) => {}
        Err(_) => return (E_FAIL, true),
    }
    b.dwStatus = DMO_OUTPUT_DATA_BUFFERF_SYNCPOINT.0 as u32;
    // SAFETY: COM calls on the held sample.
    unsafe {
        if let Ok(t) = job.held.GetSampleTime() {
            b.rtTimestamp = t;
            b.dwStatus |= DMO_OUTPUT_DATA_BUFFERF_TIME.0 as u32;
        }
        if let Ok(d) = job.held.GetSampleDuration() {
            b.rtTimelength = d;
            b.dwStatus |= DMO_OUTPUT_DATA_BUFFERF_TIMELENGTH.0 as u32;
        }
    }
    (S_OK, true)
}

unsafe extern "system" fn dmo_lock(_: *mut c_void, _: i32) -> HRESULT {
    S_OK
}

static DMO_VTBL: IMediaObject_Vtbl = IMediaObject_Vtbl {
    base__: IUnknown_Vtbl {
        QueryInterface: dmo_qi,
        AddRef: dmo_add,
        Release: dmo_rel,
    },
    GetStreamCount: dmo_count,
    GetInputStreamInfo: dmo_in_info,
    GetOutputStreamInfo: dmo_out_info,
    GetInputType: dmo_in_type,
    GetOutputType: dmo_out_type,
    SetInputType: dmo_set_in,
    SetOutputType: dmo_set_out,
    GetInputCurrentType: dmo_in_current,
    GetOutputCurrentType: dmo_out_current,
    GetInputSizeInfo: dmo_in_size,
    GetOutputSizeInfo: dmo_out_size,
    GetInputMaxLatency: dmo_get_latency,
    SetInputMaxLatency: dmo_set_latency,
    Flush: dmo_flush,
    Discontinuity: dmo_discontinuity,
    AllocateStreamingResources: dmo_resources,
    FreeStreamingResources: dmo_resources,
    GetInputStatus: dmo_in_status,
    ProcessInput: dmo_process_input,
    ProcessOutput: dmo_process_output,
    Lock: dmo_lock,
};

// ---- IPropertyStore (no properties: reads find nothing, writes are accepted) ----

#[repr(C)]
struct StoreVtbl {
    base: IUnknown_Vtbl,
    get_count: unsafe extern "system" fn(*mut c_void, *mut u32) -> HRESULT,
    get_at: unsafe extern "system" fn(*mut c_void, u32, *mut c_void) -> HRESULT,
    get_value: unsafe extern "system" fn(*mut c_void, *const c_void, *mut c_void) -> HRESULT,
    set_value: unsafe extern "system" fn(*mut c_void, *const c_void, *const c_void) -> HRESULT,
    commit: unsafe extern "system" fn(*mut c_void) -> HRESULT,
}

unsafe extern "system" fn store_qi(
    this: *mut c_void,
    iid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    let o = from_face!(this, store);
    // SAFETY: a live object reached through one of its own faces; the caller's arguments as passed.
    unsafe { query_interface(face_ptr(o), iid, out) }
}

unsafe extern "system" fn store_add(this: *mut c_void) -> u32 {
    let o = from_face!(this, store);
    // SAFETY: a live object reached through one of its own faces; the caller's arguments as passed.
    unsafe { add_ref(face_ptr(o)) }
}

unsafe extern "system" fn store_rel(this: *mut c_void) -> u32 {
    let o = from_face!(this, store);
    // SAFETY: a live object reached through one of its own faces; the caller's arguments as passed.
    unsafe { release(face_ptr(o)) }
}

unsafe extern "system" fn store_count(_: *mut c_void, n: *mut u32) -> HRESULT {
    if n.is_null() {
        return E_POINTER;
    }
    // SAFETY: checked pointer.
    unsafe { *n = 0 };
    S_OK
}

unsafe extern "system" fn store_at(_: *mut c_void, _: u32, key: *mut c_void) -> HRESULT {
    if key.is_null() {
        E_POINTER
    } else {
        E_INVALIDARG
    }
}

/// PROPVARIANT: 8 bytes of header and a pointer-pair union (16 bytes on x86, 24 on x86-64).
const PROPVARIANT_SIZE: usize = 8 + 2 * size_of::<usize>();

unsafe extern "system" fn store_get(
    _: *mut c_void,
    key: *const c_void,
    value: *mut c_void,
) -> HRESULT {
    if key.is_null() || value.is_null() {
        return E_POINTER;
    }
    // SAFETY: the caller's PROPVARIANT: VT_EMPTY.
    unsafe { std::ptr::write_bytes(value as *mut u8, 0, PROPVARIANT_SIZE) };
    S_OK
}

unsafe extern "system" fn store_set(
    _: *mut c_void,
    key: *const c_void,
    value: *const c_void,
) -> HRESULT {
    if key.is_null() || value.is_null() {
        return E_POINTER;
    }
    S_OK
}

unsafe extern "system" fn store_commit(_: *mut c_void) -> HRESULT {
    S_OK
}

static STORE_VTBL: StoreVtbl = StoreVtbl {
    base: IUnknown_Vtbl {
        QueryInterface: store_qi,
        AddRef: store_add,
        Release: store_rel,
    },
    get_count: store_count,
    get_at: store_at,
    get_value: store_get,
    set_value: store_set,
    commit: store_commit,
};

#[cfg(test)]
mod tests {
    use super::*;

    /// A controlling unknown that counts its references and hands every other IID to the inner
    /// unknown, as an aggregating object does.
    #[repr(C)]
    struct Outer {
        vtbl: &'static IUnknown_Vtbl,
        refs: AtomicU32,
        inner: *mut c_void,
    }

    unsafe extern "system" fn outer_qi(
        this: *mut c_void,
        iid: *const GUID,
        out: *mut *mut c_void,
    ) -> HRESULT {
        // SAFETY: the test's live Outer and its live inner unknown.
        unsafe {
            let o = &*(this as *const Outer);
            if *iid == IUnknown::IID {
                o.refs.fetch_add(1, Ordering::Relaxed);
                *out = this;
                return S_OK;
            }
            (outer_vtbl(o.inner).QueryInterface)(o.inner, iid, out)
        }
    }

    unsafe extern "system" fn outer_add(this: *mut c_void) -> u32 {
        // SAFETY: the test's live Outer.
        unsafe { &*(this as *const Outer) }
            .refs
            .fetch_add(1, Ordering::Relaxed)
            + 1
    }

    unsafe extern "system" fn outer_rel(this: *mut c_void) -> u32 {
        // SAFETY: the test's live Outer (never freed through this count).
        unsafe { &*(this as *const Outer) }
            .refs
            .fetch_sub(1, Ordering::Relaxed)
            - 1
    }

    static OUTER_VTBL: IUnknown_Vtbl = IUnknown_Vtbl {
        QueryInterface: outer_qi,
        AddRef: outer_add,
        Release: outer_rel,
    };

    fn vproc2_on() {
        // SAFETY: these tests build only for Windows, where set_var is SetEnvironmentVariableW
        // (thread-safe); every reader in this binary wants the switch on.
        unsafe { std::env::set_var("VMMATE_MEDIA_VPROC2", "1") };
        assert!(color::vproc2());
    }

    /// QueryInterface through a raw interface pointer.
    fn qi(p: *mut c_void, iid: &GUID) -> (HRESULT, *mut c_void) {
        let mut out = std::ptr::null_mut();
        // SAFETY: p is a live COM interface.
        let hr = unsafe { (outer_vtbl(p).QueryInterface)(p, iid, &mut out) };
        (hr, out)
    }

    fn release(p: *mut c_void) -> u32 {
        // SAFETY: p is a live COM interface with a reference we own.
        unsafe { (outer_vtbl(p).Release)(p) }
    }

    #[test]
    fn aggregated_colour_converter_delegates_every_face() {
        vproc2_on();
        let mut outer = Outer {
            vtbl: &OUTER_VTBL,
            refs: AtomicU32::new(1),
            inner: std::ptr::null_mut(),
        };
        let op = &mut outer as *mut Outer as *mut c_void;
        let mut inner = std::ptr::null_mut();
        // SAFETY: inner is writable; outer outlives the object.
        let hr = unsafe { create_v2(&CLSID_COLOR_CONVERT_DMO, op, &IMFTransform::IID, &mut inner) };
        assert_eq!(
            hr,
            Some(CLASS_E_NOAGGREGATION),
            "aggregation asks for IUnknown"
        );
        // SAFETY: as above.
        let hr = unsafe { create_v2(&CLSID_COLOR_CONVERT_DMO, op, &IUnknown::IID, &mut inner) };
        assert_eq!(hr, Some(S_OK));
        outer.inner = inner;
        for iid in [IMFTransform::IID, IMediaObject::IID, IID_IPROPERTY_STORE] {
            let (hr, face) = qi(inner, &iid);
            assert_eq!(hr, S_OK, "{iid:?}");
            assert_eq!(
                outer.refs.load(Ordering::Relaxed),
                2,
                "the face counts on the outer"
            );
            let (hr, unk) = qi(face, &IUnknown::IID);
            assert_eq!((hr, unk), (S_OK, op), "identity is the outer's");
            assert_eq!(release(unk), 2);
            assert_eq!(release(face), 1);
        }
        let (hr, same) = qi(inner, &IUnknown::IID);
        assert_eq!(
            (hr, same),
            (S_OK, inner),
            "the inner unknown answers IUnknown with itself"
        );
        assert_eq!(release(same), 1);
        assert_eq!(outer.refs.load(Ordering::Relaxed), 1);
        assert_eq!(release(inner), 0);
    }

    #[test]
    fn colour_converter_faces_share_one_identity() {
        vproc2_on();
        let mut t = std::ptr::null_mut();
        // SAFETY: t is writable.
        let hr = unsafe {
            create_v2(
                &CLSID_COLOR_CONVERT_DMO,
                std::ptr::null_mut(),
                &IMFTransform::IID,
                &mut t,
            )
        };
        assert_eq!(hr, Some(S_OK));
        for iid in [IMFTransform::IID, IMediaObject::IID, IID_IPROPERTY_STORE] {
            let (hr, face) = qi(t, &iid);
            assert_eq!(hr, S_OK, "{iid:?}");
            let (hr, unk) = qi(face, &IUnknown::IID);
            assert_eq!((hr, unk), (S_OK, t));
            assert_eq!(release(unk), 2);
            assert_eq!(release(face), 1);
        }
        assert_eq!(release(t), 0);
    }

    /// An application buffer whose first Lock waits for the test (so one conversion is held
    /// mid-way while another thread calls in).
    #[repr(C)]
    struct SlowBuf {
        vtbl: &'static IMFMediaBuffer_Vtbl,
        refs: AtomicU32,
        data: std::cell::UnsafeCell<Vec<u8>>,
        len: AtomicU32,
        block: std::sync::atomic::AtomicBool,
        gate: std::sync::Barrier,
    }

    unsafe extern "system" fn sb_qi(
        this: *mut c_void,
        iid: *const GUID,
        out: *mut *mut c_void,
    ) -> HRESULT {
        // SAFETY: the test's live buffer and the caller's pointers.
        unsafe {
            if *iid == IUnknown::IID || *iid == IMFMediaBuffer::IID {
                sb_add(this);
                *out = this;
                return S_OK;
            }
            *out = std::ptr::null_mut();
            E_NOINTERFACE
        }
    }

    unsafe extern "system" fn sb_add(this: *mut c_void) -> u32 {
        // SAFETY: the test's live buffer.
        unsafe { &*(this as *const SlowBuf) }
            .refs
            .fetch_add(1, Ordering::Relaxed)
            + 1
    }

    unsafe extern "system" fn sb_rel(this: *mut c_void) -> u32 {
        // SAFETY: the test's buffer, freed with its last reference.
        unsafe {
            let n = (*(this as *const SlowBuf))
                .refs
                .fetch_sub(1, Ordering::AcqRel)
                - 1;
            if n == 0 {
                drop(Box::from_raw(this as *mut SlowBuf));
            }
            n
        }
    }

    unsafe extern "system" fn sb_lock(
        this: *mut c_void,
        p: *mut *mut u8,
        max: *mut u32,
        cur: *mut u32,
    ) -> HRESULT {
        // SAFETY: the test's live buffer and the caller's out-pointers (each may be null).
        unsafe {
            let b = &*(this as *const SlowBuf);
            if b.block.swap(false, Ordering::AcqRel) {
                b.gate.wait();
                b.gate.wait();
            }
            let v = &mut *b.data.get();
            *p = v.as_mut_ptr();
            if !max.is_null() {
                *max = v.len() as u32;
            }
            if !cur.is_null() {
                *cur = b.len.load(Ordering::Relaxed);
            }
        }
        S_OK
    }

    unsafe extern "system" fn sb_unlock(_: *mut c_void) -> HRESULT {
        S_OK
    }

    unsafe extern "system" fn sb_get_len(this: *mut c_void, n: *mut u32) -> HRESULT {
        // SAFETY: as in sb_lock.
        unsafe { *n = (*(this as *const SlowBuf)).len.load(Ordering::Relaxed) };
        S_OK
    }

    unsafe extern "system" fn sb_set_len(this: *mut c_void, n: u32) -> HRESULT {
        // SAFETY: as in sb_lock.
        unsafe { (*(this as *const SlowBuf)).len.store(n, Ordering::Relaxed) };
        S_OK
    }

    unsafe extern "system" fn sb_max(this: *mut c_void, n: *mut u32) -> HRESULT {
        // SAFETY: as in sb_lock.
        unsafe { *n = (*(*(this as *const SlowBuf)).data.get()).len() as u32 };
        S_OK
    }

    static SB_VTBL: IMFMediaBuffer_Vtbl = IMFMediaBuffer_Vtbl {
        base__: IUnknown_Vtbl {
            QueryInterface: sb_qi,
            AddRef: sb_add,
            Release: sb_rel,
        },
        Lock: sb_lock,
        Unlock: sb_unlock,
        GetCurrentLength: sb_get_len,
        SetCurrentLength: sb_set_len,
        GetMaxLength: sb_max,
    };

    fn video_type(subtype: &GUID, w: u32, h: u32) -> IMFMediaType {
        // SAFETY: plain mfplat calls on a new type.
        unsafe {
            let t = MFCreateMediaType().unwrap();
            t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).unwrap();
            t.SetGUID(&MF_MT_SUBTYPE, subtype).unwrap();
            t.SetUINT64(&MF_MT_FRAME_SIZE, (u64::from(w) << 32) | u64::from(h))
                .unwrap();
            t
        }
    }

    fn memory_sample(n: u32) -> IMFSample {
        // SAFETY: plain mfplat calls on new objects.
        unsafe {
            let b = MFCreateMemoryBuffer(n).unwrap();
            b.SetCurrentLength(n).unwrap();
            let s = MFCreateSample().unwrap();
            s.AddBuffer(&b).unwrap();
            s
        }
    }

    fn output(t: &IMFTransform, sample: &IMFSample) -> HRESULT {
        let mut buf = [MFT_OUTPUT_DATA_BUFFER {
            dwStreamID: 0,
            pSample: std::mem::ManuallyDrop::new(Some(sample.clone())),
            dwStatus: 0,
            pEvents: std::mem::ManuallyDrop::new(None),
        }];
        let mut status = 0;
        // SAFETY: a live transform; the description is ours.
        let r = unsafe { t.ProcessOutput(0, &mut buf, &mut status) };
        // SAFETY: the sample reference the description took.
        unsafe { std::mem::ManuallyDrop::drop(&mut buf[0].pSample) };
        r.map_or_else(|e| e.code(), |()| S_OK)
    }

    /// One input gives one output: a ProcessOutput racing a running conversion gets
    /// NEED_MORE_INPUT, ProcessInput stays NOTACCEPTING meanwhile, and a too-small output buffer
    /// keeps the input for the next call.
    #[test]
    fn one_conversion_at_a_time() {
        vproc2_on();
        let (w, h) = (16u32, 16u32);
        let (nv12, rgb32) = ((w * h * 3 / 2) as usize, w * h * 4);
        // SAFETY: plain mfplat startup.
        unsafe { MFStartup(MF_VERSION, MFSTARTUP_FULL).unwrap() };
        let mut p = std::ptr::null_mut();
        // SAFETY: p is writable.
        let hr = unsafe {
            create_v2(
                &CLSID_COLOR_CONVERT_DMO,
                std::ptr::null_mut(),
                &IMFTransform::IID,
                &mut p,
            )
        };
        assert_eq!(hr, Some(S_OK));
        // SAFETY: p is the new transform's IMFTransform, whose reference this takes.
        let t = unsafe { IMFTransform::from_raw(p) };
        // SAFETY: COM calls on the live transform.
        unsafe {
            t.SetInputType(0, &video_type(&MFVideoFormat_NV12, w, h), 0)
                .unwrap();
            t.SetOutputType(0, &video_type(&MFVideoFormat_RGB32, w, h), 0)
                .unwrap();
        }
        let slow = Box::into_raw(Box::new(SlowBuf {
            vtbl: &SB_VTBL,
            refs: AtomicU32::new(1),
            data: std::cell::UnsafeCell::new(vec![0x80; nv12]),
            len: AtomicU32::new(nv12 as u32),
            block: std::sync::atomic::AtomicBool::new(false),
            gate: std::sync::Barrier::new(2),
        }));
        // SAFETY: our buffer's first reference moves into the wrapper; the sample takes another.
        let input = unsafe {
            let b = IMFMediaBuffer::from_raw(slow as *mut c_void);
            let s = MFCreateSample().unwrap();
            s.AddBuffer(&b).unwrap();
            s.SetSampleTime(1234).unwrap();
            s
        };
        // SAFETY: COM call on the live transform.
        unsafe { t.ProcessInput(0, &input, 0).unwrap() };
        assert_eq!(output(&t, &memory_sample(100)), MF_E_BUFFERTOOSMALL);
        // SAFETY: as above.
        let again = unsafe { t.ProcessInput(0, &input, 0) };
        assert_eq!(
            again.map_or_else(|e| e.code(), |()| S_OK),
            MF_E_NOTACCEPTING,
            "kept"
        );
        // the buffer now blocks on its next Lock, the worker's conversion
        // SAFETY: the buffer lives while the input sample holds it.
        unsafe { (*slow).block.store(true, Ordering::Release) };
        let (tp, op) = (
            t.as_raw() as usize,
            memory_sample(rgb32).into_raw() as usize,
        );
        let worker = std::thread::spawn(move || {
            // SAFETY: the transform outlives the thread (joined below), borrowed; the sample's
            // reference moves here.
            unsafe {
                let tp = tp as *mut c_void;
                let t = IMFTransform::from_raw_borrowed(&tp).unwrap();
                output(t, &IMFSample::from_raw(op as *mut c_void))
            }
        });
        // SAFETY: the buffer lives while the input sample holds it.
        let gate = unsafe { &(*slow).gate };
        gate.wait();
        assert_eq!(
            output(&t, &memory_sample(rgb32)),
            MF_E_TRANSFORM_NEED_MORE_INPUT
        );
        // SAFETY: as above.
        let busy = unsafe { t.ProcessInput(0, &memory_sample(nv12 as u32), 0) };
        assert_eq!(busy.map_or_else(|e| e.code(), |()| S_OK), MF_E_NOTACCEPTING);
        gate.wait();
        assert_eq!(worker.join().unwrap(), S_OK);
        assert_eq!(
            output(&t, &memory_sample(rgb32)),
            MF_E_TRANSFORM_NEED_MORE_INPUT,
            "one output"
        );
        // SAFETY: as above.
        unsafe { t.ProcessInput(0, &memory_sample(nv12 as u32), 0).unwrap() };
        assert_eq!(output(&t, &memory_sample(rgb32)), S_OK);
    }
}

//! `CLSID_MSH264EncoderMFT`: uncompressed frames (IYUV, YV12, NV12, YUY2) in, H.264 Annex B
//! access units out, on VideoToolbox (`vtenc.rs`, through the native call gate). Behaviour from
//! Microsoft's H.264 encoder documentation, checked against Wine's mf transform tests:
//! - the output type comes first (frame size, rate, bit rate, interlace mode); input types are
//!   enumerated from it and must agree with it;
//! - the caller provides output samples (MFT_OUTPUT_STREAM_INFO dwFlags 0), sized from the frame
//!   size; key frames carry MFSampleExtension_CleanPoint;
//! - ICodecAPI answers for the mean bit rate and GOP size it can apply (the rest: E_NOTIMPL).
//!
//! Security: the frame size is bounded when the output type is set (even, at most 8192), the
//! input frame's length and stride are checked against the size on both sides of the call gate,
//! and the encoded queue is bounded (MF_E_NOTACCEPTING).
//!
//! - MF_MT_MPEG_SEQUENCE_HEADER on the output type from SetOutputType on (a throw-away
//!   VideoToolbox session encodes one grey frame for the parameter sets).
//!
//! Not yet: rate control modes and quality settings, the D3D input path.

use super::native::NativeEncoder;
use super::types;
use super::vproc::Locked;
use crate::abi;
use std::ffi::c_void;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};
use windows::Win32::Foundation::{
    E_FAIL, E_INVALIDARG, E_NOINTERFACE, E_NOTIMPL, E_OUTOFMEMORY, E_POINTER, S_OK,
};
use windows::Win32::Media::MediaFoundation::*;
use windows_core::{GUID, HRESULT, IUnknown, Interface};

/// Input subtypes in Windows' order, with the native layout each uses.
pub const INPUTS: [(GUID, u32); 4] = [
    (MFVideoFormat_IYUV, abi::ENC_I420),
    (MFVideoFormat_YV12, abi::ENC_YV12),
    (MFVideoFormat_NV12, abi::ENC_NV12),
    (MFVideoFormat_YUY2, abi::ENC_YUY2),
];
pub const OUTPUTS: [GUID; 1] = [MFVideoFormat_H264];

/// Largest frame side accepted (the native encoder's bound).
const MAX_SIDE: u32 = 8192;
/// Encoded access units waiting before ProcessInput refuses more input.
const MAX_QUEUED: u32 = 16;

#[derive(Clone)]
struct Output {
    ty: IMFMediaType,
    width: u32,
    height: u32,
    rate: (u32, u32),
    bitrate: u32,
}

#[derive(Clone)]
struct Input {
    ty: IMFMediaType,
    layout: u32,
    /// Bytes per row of the first plane (negative: bottom-up), for buffers without a pitch.
    stride: isize,
}

struct State {
    output: Option<Output>,
    input: Option<Input>,
    encoder: Option<NativeEncoder>,
    /// ICodecAPI values the caller set (applied when the encoder is created).
    mean_bitrate: Option<u32>,
    gop: Option<u32>,
}

#[repr(C)]
pub struct Mft {
    vtbl: &'static Vtbl,
    /// ICodecAPI: a second interface pointer.
    codec: &'static CodecVtbl,
    refs: AtomicU32,
    attributes: IMFAttributes,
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

/// Creates the encoder and returns `iid` on it.
///
/// # Safety
/// `out` is writable.
pub unsafe fn create(iid: &GUID, out: *mut *mut c_void) -> HRESULT {
    let build = || -> windows_core::Result<Box<Mft>> {
        let mut a = None;
        // SAFETY: out-pointer to a local; COM call on the new store.
        unsafe {
            MFCreateAttributes(&mut a, 2)?;
        }
        let attributes: IMFAttributes = a.ok_or(windows_core::Error::from(E_OUTOFMEMORY))?;
        // SAFETY: COM call on the new store.
        unsafe { attributes.SetUINT32(&MFT_ENCODER_SUPPORTS_CONFIG_EVENT, 1)? };
        Ok(Box::new(Mft {
            vtbl: &VTBL,
            codec: &CODEC_VTBL,
            refs: AtomicU32::new(1),
            attributes,
            state: Mutex::new(State {
                output: None,
                input: None,
                encoder: None,
                mean_bitrate: None,
                gop: None,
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

unsafe extern "system" fn query_interface(
    this: Ptr,
    iid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    if out.is_null() || iid.is_null() {
        return E_POINTER;
    }
    // SAFETY: checked pointers; this is live.
    unsafe {
        if *iid == IUnknown::IID || *iid == IMFTransform::IID {
            add_ref(this);
            *out = this as *mut c_void;
            S_OK
        } else if *iid == ICodecAPI::IID {
            add_ref(this);
            *out = &(*this).codec as *const &CodecVtbl as *mut c_void;
            S_OK
        } else {
            *out = std::ptr::null_mut();
            E_NOINTERFACE
        }
    }
}

unsafe extern "system" fn add_ref(this: Ptr) -> u32 {
    unsafe { obj(this) }.refs.fetch_add(1, Ordering::Relaxed) + 1
}

unsafe extern "system" fn release(this: Ptr) -> u32 {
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

unsafe extern "system" fn get_input_stream_info(
    _: Ptr,
    id: u32,
    info: *mut MFT_INPUT_STREAM_INFO,
) -> HRESULT {
    if id != 0 {
        return MF_E_INVALIDSTREAMNUMBER;
    }
    if info.is_null() {
        return E_POINTER;
    }
    // SAFETY: checked pointer.
    unsafe { *info = MFT_INPUT_STREAM_INFO::default() };
    S_OK
}

/// The output buffer size for a frame size: 1.875 bytes per pixel of the macroblock-aligned
/// frame (0x3bc400 for 1920x1080, as Windows reports).
fn output_size(width: u32, height: u32) -> u32 {
    let h = height.div_ceil(16) * 16;
    (width as u64 * h as u64 * 15 / 8).min(u32::MAX as u64) as u32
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
    let s = unsafe { obj(this) }.state.lock().unwrap();
    let size = s
        .output
        .as_ref()
        .map_or(0, |o| output_size(o.width, o.height));
    // SAFETY: checked pointer.
    unsafe {
        *info = MFT_OUTPUT_STREAM_INFO {
            dwFlags: 0,
            cbSize: size,
            cbAlignment: 0,
        }
    };
    S_OK
}

unsafe extern "system" fn get_attributes(this: Ptr, out: *mut *mut c_void) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }
    // SAFETY: checked pointer; the clone's reference goes to the caller.
    unsafe { *out = obj(this).attributes.clone().into_raw() };
    S_OK
}

unsafe extern "system" fn get_input_stream_attributes(
    _: Ptr,
    _: u32,
    _: *mut *mut c_void,
) -> HRESULT {
    E_NOTIMPL
}

unsafe extern "system" fn get_output_stream_attributes(
    _: Ptr,
    _: u32,
    _: *mut *mut c_void,
) -> HRESULT {
    E_NOTIMPL
}

unsafe extern "system" fn delete_input_stream(_: Ptr, _: u32) -> HRESULT {
    E_NOTIMPL
}

unsafe extern "system" fn add_input_streams(_: Ptr, _: u32, _: *const u32) -> HRESULT {
    E_NOTIMPL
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

/// The input type for `subtype` that agrees with the output type.
fn input_type(output: &Output, subtype: &GUID) -> windows_core::Result<IMFMediaType> {
    let t = types::bare(&MFMediaType_Video, subtype)?;
    let o: &IMFAttributes = &output.ty;
    // SAFETY: COM calls on live media types.
    unsafe {
        t.SetUINT64(&MF_MT_FRAME_SIZE, o.GetUINT64(&MF_MT_FRAME_SIZE)?)?;
        t.SetUINT64(&MF_MT_FRAME_RATE, o.GetUINT64(&MF_MT_FRAME_RATE)?)?;
        t.SetUINT32(&MF_MT_INTERLACE_MODE, o.GetUINT32(&MF_MT_INTERLACE_MODE)?)?;
        let range = o
            .GetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE)
            .unwrap_or(MFNominalRange_Wide.0 as u32);
        t.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, range)?;
        let par = o
            .GetUINT64(&MF_MT_PIXEL_ASPECT_RATIO)
            .unwrap_or(1 << 32 | 1);
        t.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, par)?;
    }
    Ok(t)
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
    // SAFETY: checked pointer.
    unsafe { *out = std::ptr::null_mut() };
    let s = unsafe { obj(this) }.state.lock().unwrap();
    let Some(output) = &s.output else {
        return MF_E_TRANSFORM_TYPE_NOT_SET;
    };
    match INPUTS.get(index as usize) {
        Some((g, _)) => unsafe { give_type(input_type(output, g), out) },
        None => MF_E_NO_MORE_TYPES,
    }
}

unsafe extern "system" fn get_output_available_type(
    _: Ptr,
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
    // SAFETY: checked pointer.
    unsafe { *out = std::ptr::null_mut() };
    match OUTPUTS.get(index as usize) {
        Some(g) => unsafe { give_type(types::bare(&MFMediaType_Video, g), out) },
        None => MF_E_NO_MORE_TYPES,
    }
}

unsafe extern "system" fn set_input_type(
    this: Ptr,
    id: u32,
    ty: *mut c_void,
    flags: u32,
) -> HRESULT {
    if id != 0 {
        return MF_E_INVALIDSTREAMNUMBER;
    }
    let test = flags & MFT_SET_TYPE_TEST_ONLY.0 as u32 != 0;
    let mut s = unsafe { obj(this) }.state.lock().unwrap();
    // SAFETY: a borrowed interface pointer from the caller.
    let Some(t) = (unsafe { IMFMediaType::from_raw_borrowed(&ty) }) else {
        if !test {
            s.input = None;
            s.encoder = None;
        }
        return S_OK;
    };
    let Some(output) = s.output.clone() else {
        return MF_E_TRANSFORM_TYPE_NOT_SET;
    };
    let (Some(major), Some(subtype)) = (
        types::guid(t, &MF_MT_MAJOR_TYPE),
        types::guid(t, &MF_MT_SUBTYPE),
    ) else {
        return E_INVALIDARG;
    };
    if major != MFMediaType_Video {
        return MF_E_INVALIDMEDIATYPE;
    }
    let Some(&(_, layout)) = INPUTS.iter().find(|(g, _)| *g == subtype) else {
        return MF_E_INVALIDMEDIATYPE;
    };
    if types::ratio(t, &MF_MT_FRAME_SIZE).is_none() || types::ratio(t, &MF_MT_FRAME_RATE).is_none()
    {
        return MF_E_INVALIDMEDIATYPE;
    }
    // Every attribute both types carry must agree with the output type.
    let good = match input_type(&output, &subtype) {
        Ok(g) => g,
        Err(e) => return e.code(),
    };
    // SAFETY: COM call on live media types.
    match unsafe { good.Compare(t, MF_ATTRIBUTES_MATCH_INTERSECTION) } {
        Ok(same) if same.as_bool() => {}
        _ => return MF_E_INVALIDMEDIATYPE,
    }
    if test {
        return S_OK;
    }
    let w = output.width as isize;
    let stride = types::u32_of(t, &MF_MT_DEFAULT_STRIDE)
        .map(|v| v as i32 as isize)
        .filter(|v| *v != 0)
        .unwrap_or(if layout == abi::ENC_YUY2 { 2 * w } else { w });
    let ty = match types::copy(t) {
        Ok(c) => c,
        Err(e) => return e.code(),
    };
    s.input = Some(Input { ty, layout, stride });
    s.encoder = None;
    S_OK
}

unsafe extern "system" fn set_output_type(
    this: Ptr,
    id: u32,
    ty: *mut c_void,
    flags: u32,
) -> HRESULT {
    if id != 0 {
        return MF_E_INVALIDSTREAMNUMBER;
    }
    let test = flags & MFT_SET_TYPE_TEST_ONLY.0 as u32 != 0;
    let mut s = unsafe { obj(this) }.state.lock().unwrap();
    // SAFETY: a borrowed interface pointer from the caller.
    let Some(t) = (unsafe { IMFMediaType::from_raw_borrowed(&ty) }) else {
        if !test {
            s.input = None;
            s.output = None;
            s.encoder = None;
        }
        return S_OK;
    };
    let (Some(major), Some(subtype)) = (
        types::guid(t, &MF_MT_MAJOR_TYPE),
        types::guid(t, &MF_MT_SUBTYPE),
    ) else {
        return E_INVALIDARG;
    };
    if major != MFMediaType_Video || !OUTPUTS.contains(&subtype) {
        return MF_E_INVALIDMEDIATYPE;
    }
    let Some((width, height)) = types::ratio(t, &MF_MT_FRAME_SIZE) else {
        return MF_E_INVALIDMEDIATYPE;
    };
    // Caller-supplied frame size: bounded before anything is sized from it.
    if width == 0
        || height == 0
        || width > MAX_SIDE
        || height > MAX_SIDE
        || width % 2 != 0
        || height % 2 != 0
    {
        return MF_E_INVALIDMEDIATYPE;
    }
    if test {
        return S_OK;
    }
    let (Some(rate), Some(bitrate), Some(_)) = (
        types::ratio(t, &MF_MT_FRAME_RATE),
        types::u32_of(t, &MF_MT_AVG_BITRATE),
        types::u32_of(t, &MF_MT_INTERLACE_MODE),
    ) else {
        return MF_E_INVALIDMEDIATYPE;
    };
    let ty = match types::copy(t) {
        Ok(c) => c,
        Err(e) => return e.code(),
    };
    // MF_MT_MPEG_SEQUENCE_HEADER, as Windows' encoder puts on its output type (muxers and sink
    // writers read it before the first sample): the parameter sets of an encoder with these
    // settings, from a throw-away one (VideoToolbox makes them with a first frame).
    let settings = abi::CreateEnc {
        version: abi::VERSION,
        width,
        height,
        rate_num: rate.0,
        rate_den: rate.1,
        bitrate: s.mean_bitrate.unwrap_or(bitrate),
        gop: s.gop.unwrap_or(0),
        _pad: 0,
    };
    if let Some(header) = cached_header(&settings) {
        // SAFETY: COM call on our own copy.
        let _ = unsafe { ty.SetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &header) };
    }
    s.output = Some(Output {
        ty,
        width,
        height,
        rate,
        bitrate,
    });
    s.input = None;
    s.encoder = None;
    S_OK
}

unsafe fn current_type(this: Ptr, id: u32, out: *mut *mut c_void, output: bool) -> HRESULT {
    if id != 0 {
        return MF_E_INVALIDSTREAMNUMBER;
    }
    if out.is_null() {
        return E_POINTER;
    }
    let s = unsafe { obj(this) }.state.lock().unwrap();
    let t = if output {
        s.output.as_ref().map(|o| &o.ty)
    } else {
        s.input.as_ref().map(|i| &i.ty)
    };
    match t {
        Some(t) => unsafe { give_type(types::copy(t), out) },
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
    let mut s = unsafe { obj(this) }.state.lock().unwrap();
    if s.input.is_none() {
        return MF_E_TRANSFORM_TYPE_NOT_SET;
    }
    let full = s
        .encoder
        .as_mut()
        .is_some_and(|e| e.peek().queued >= MAX_QUEUED);
    // SAFETY: checked pointer.
    unsafe {
        *flags = if full {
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
    let mut s = unsafe { obj(this) }.state.lock().unwrap();
    if s.input.is_none() || s.output.is_none() {
        return MF_E_TRANSFORM_TYPE_NOT_SET;
    }
    let ready = s.encoder.as_mut().is_some_and(|e| e.peek().available != 0);
    // SAFETY: checked pointer.
    unsafe {
        *flags = if ready {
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

unsafe extern "system" fn process_message(this: Ptr, msg: MFT_MESSAGE_TYPE, _: usize) -> HRESULT {
    let mut s = unsafe { obj(this) }.state.lock().unwrap();
    if msg == MFT_MESSAGE_COMMAND_DRAIN
        && let Some(e) = s.encoder.as_mut()
    {
        e.drain();
    }
    if msg == MFT_MESSAGE_COMMAND_FLUSH {
        // Nothing submitted before a flush comes out after it: a new session at the next frame.
        s.encoder = None;
    }
    S_OK
}

/// The buffer of a sample (its only one, or all of them joined).
unsafe fn buffer_of(sample: &IMFSample) -> windows_core::Result<IMFMediaBuffer> {
    // SAFETY: COM calls on a live sample.
    unsafe {
        match sample.GetBufferCount()? {
            0 => Err(E_INVALIDARG.into()),
            1 => sample.GetBufferByIndex(0),
            _ => sample.ConvertToContiguousBuffer(),
        }
    }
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
    let o = unsafe { obj(this) };
    let mut s = o.state.lock().unwrap();
    let (Some(output), Some(input)) = (s.output.clone(), s.input.clone()) else {
        return MF_E_TRANSFORM_TYPE_NOT_SET;
    };
    // SAFETY: a borrowed interface pointer from the caller.
    let Some(sample) = (unsafe { IMFSample::from_raw_borrowed(&sample) }) else {
        return E_POINTER;
    };
    if s.encoder.is_none() {
        let p = abi::CreateEnc {
            version: abi::VERSION,
            width: output.width,
            height: output.height,
            rate_num: output.rate.0,
            rate_den: output.rate.1,
            bitrate: s.mean_bitrate.unwrap_or(output.bitrate),
            gop: s.gop.unwrap_or(0),
            _pad: 0,
        };
        match NativeEncoder::new(&p) {
            Some(e) => s.encoder = Some(e),
            None => return E_FAIL,
        }
    }
    let Some(enc) = s.encoder.as_mut() else {
        return E_FAIL;
    };
    if enc.peek().queued >= MAX_QUEUED {
        return MF_E_NOTACCEPTING;
    }
    // SAFETY: COM calls on the caller's sample; the buffer stays locked while it is encoded
    // (the native side copies the frame before returning).
    unsafe {
        let time = sample.GetSampleTime().unwrap_or(0);
        let duration = sample.GetSampleDuration().unwrap_or(0);
        let Ok(buffer) = buffer_of(sample) else {
            return E_INVALIDARG;
        };
        let Ok(locked) = Locked::new(buffer) else {
            return E_FAIL;
        };
        let (p, len, stride) = locked.frame_at(input.stride);
        if p.is_null() {
            return E_FAIL;
        }
        let data = std::slice::from_raw_parts(p as *const u8, len);
        match enc.push(data, stride, input.layout, time, duration) {
            abi::OK => S_OK,
            abi::E_ARGS => E_INVALIDARG,
            _ => E_FAIL,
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
    // SAFETY: the caller's one buffer and its status word.
    let (buf, status) = unsafe { (&mut *buffers, &mut *status) };
    *status = 0;
    buf.dwStatus = 0;
    let mut s = unsafe { obj(this) }.state.lock().unwrap();
    if s.input.is_none() || s.output.is_none() {
        return MF_E_TRANSFORM_TYPE_NOT_SET;
    }
    let Some(enc) = s.encoder.as_mut() else {
        return MF_E_TRANSFORM_NEED_MORE_INPUT;
    };
    let next = enc.peek();
    if next.available == 0 {
        return MF_E_TRANSFORM_NEED_MORE_INPUT;
    }
    let Some(out_sample) = (*buf.pSample).as_ref() else {
        return E_INVALIDARG;
    };
    // SAFETY: COM calls on the caller's sample; its buffer is locked while written.
    unsafe {
        let Ok(buffer) = buffer_of(out_sample) else {
            return E_INVALIDARG;
        };
        let (mut p, mut max) = (std::ptr::null_mut(), 0u32);
        if buffer.Lock(&mut p, Some(&mut max), None).is_err() || p.is_null() {
            return E_FAIL;
        }
        if (max as u64) < next.len {
            let _ = buffer.Unlock();
            return MF_E_BUFFERTOOSMALL;
        }
        let r = enc.pop(std::slice::from_raw_parts_mut(p, max as usize));
        let _ = buffer.Unlock();
        let Ok(n) = r else {
            return E_FAIL;
        };
        let _ = buffer.SetCurrentLength(n as u32);
        let _ = out_sample.SetSampleTime(next.time);
        if next.duration > 0 {
            let _ = out_sample.SetSampleDuration(next.duration);
        }
        if next.key != 0 {
            let _ = out_sample.SetUINT32(&MFSampleExtension_CleanPoint, 1);
        } else {
            let _ = out_sample.DeleteItem(&MFSampleExtension_CleanPoint);
        }
    }
    S_OK
}

/// ICodecAPI, the encoder's second interface.
#[repr(C)]
struct CodecVtbl {
    query_interface:
        unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    is_supported: unsafe extern "system" fn(*mut c_void, *const GUID) -> HRESULT,
    is_modifiable: unsafe extern "system" fn(*mut c_void, *const GUID) -> HRESULT,
    get_parameter_range: unsafe extern "system" fn(
        *mut c_void,
        *const GUID,
        *mut c_void,
        *mut c_void,
        *mut c_void,
    ) -> HRESULT,
    get_parameter_values:
        unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void, *mut u32) -> HRESULT,
    get_default_value: unsafe extern "system" fn(*mut c_void, *const GUID, *mut c_void) -> HRESULT,
    get_value: unsafe extern "system" fn(*mut c_void, *const GUID, *mut c_void) -> HRESULT,
    set_value: unsafe extern "system" fn(*mut c_void, *const GUID, *const c_void) -> HRESULT,
    register_for_event: unsafe extern "system" fn(*mut c_void, *const GUID, isize) -> HRESULT,
    unregister_for_event: unsafe extern "system" fn(*mut c_void, *const GUID) -> HRESULT,
    set_all_defaults: unsafe extern "system" fn(*mut c_void) -> HRESULT,
    set_value_with_notify: unsafe extern "system" fn(
        *mut c_void,
        *const GUID,
        *const c_void,
        *mut *mut GUID,
        *mut u32,
    ) -> HRESULT,
    set_all_defaults_with_notify:
        unsafe extern "system" fn(*mut c_void, *mut *mut GUID, *mut u32) -> HRESULT,
    get_all_settings: unsafe extern "system" fn(*mut c_void, *mut c_void) -> HRESULT,
    set_all_settings: unsafe extern "system" fn(*mut c_void, *mut c_void) -> HRESULT,
    set_all_settings_with_notify:
        unsafe extern "system" fn(*mut c_void, *mut c_void, *mut *mut GUID, *mut u32) -> HRESULT,
}

static CODEC_VTBL: CodecVtbl = CodecVtbl {
    query_interface: c_query_interface,
    add_ref: c_add_ref,
    release: c_release,
    is_supported: c_is_supported,
    is_modifiable: c_is_supported,
    get_parameter_range: c_get_parameter_range,
    get_parameter_values: c_get_parameter_values,
    get_default_value: c_get_default_value,
    get_value: c_get_value,
    set_value: c_set_value,
    register_for_event: c_register_for_event,
    unregister_for_event: c_unregister_for_event,
    set_all_defaults: c_set_all_defaults,
    set_value_with_notify: c_set_value_with_notify,
    set_all_defaults_with_notify: c_set_all_defaults_with_notify,
    get_all_settings: c_all_settings,
    set_all_settings: c_all_settings,
    set_all_settings_with_notify: c_set_all_settings_with_notify,
};

/// The object behind the ICodecAPI pointer (it points at `Mft::codec`).
fn from_codec(this: *mut c_void) -> Ptr {
    (this as usize - std::mem::offset_of!(Mft, codec)) as Ptr
}

unsafe extern "system" fn c_query_interface(
    this: *mut c_void,
    iid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    unsafe { query_interface(from_codec(this), iid, out) }
}

unsafe extern "system" fn c_add_ref(this: *mut c_void) -> u32 {
    unsafe { add_ref(from_codec(this)) }
}

unsafe extern "system" fn c_release(this: *mut c_void) -> u32 {
    unsafe { release(from_codec(this)) }
}

/// The settings this encoder applies.
fn supported(api: *const GUID) -> Option<GUID> {
    // SAFETY: null checked; the caller's GUID.
    let g = unsafe { api.as_ref() }?;
    [CODECAPI_AVEncCommonMeanBitRate, CODECAPI_AVEncMPVGOPSize]
        .contains(g)
        .then_some(*g)
}

unsafe extern "system" fn c_is_supported(_: *mut c_void, api: *const GUID) -> HRESULT {
    if api.is_null() {
        return E_POINTER;
    }
    if supported(api).is_some() {
        S_OK
    } else {
        E_NOTIMPL
    }
}

unsafe extern "system" fn c_get_parameter_range(
    _: *mut c_void,
    _: *const GUID,
    _: *mut c_void,
    _: *mut c_void,
    _: *mut c_void,
) -> HRESULT {
    E_NOTIMPL
}

unsafe extern "system" fn c_get_parameter_values(
    _: *mut c_void,
    _: *const GUID,
    _: *mut *mut c_void,
    _: *mut u32,
) -> HRESULT {
    E_NOTIMPL
}

unsafe extern "system" fn c_get_default_value(
    _: *mut c_void,
    _: *const GUID,
    _: *mut c_void,
) -> HRESULT {
    E_NOTIMPL
}

/// VARIANT: `vt` (u16) at offset 0, the value at offset 8.
const VT_I4: u16 = 3;
const VT_UI4: u16 = 19;
const VT_UI8: u16 = 21;
const VT_INT: u16 = 22;
const VT_UINT: u16 = 23;

unsafe extern "system" fn c_get_value(
    this: *mut c_void,
    api: *const GUID,
    v: *mut c_void,
) -> HRESULT {
    if v.is_null() {
        return E_POINTER;
    }
    let Some(g) = supported(api) else {
        return E_NOTIMPL;
    };
    let s = unsafe { obj(from_codec(this)) }.state.lock().unwrap();
    let value = if g == CODECAPI_AVEncCommonMeanBitRate {
        s.mean_bitrate
    } else {
        s.gop
    };
    // Only values the caller set are reported (the defaults are VideoToolbox's own).
    let Some(value) = value else { return E_NOTIMPL };
    // SAFETY: the caller's VARIANT (at least 16 bytes on every architecture).
    unsafe {
        std::ptr::write_bytes(v as *mut u8, 0, 16);
        (v as *mut u16).write_unaligned(VT_UI4);
        ((v as *mut u8).add(8) as *mut u32).write_unaligned(value);
    }
    S_OK
}

unsafe extern "system" fn c_set_value(
    this: *mut c_void,
    api: *const GUID,
    v: *const c_void,
) -> HRESULT {
    if v.is_null() || api.is_null() {
        return E_POINTER;
    }
    let Some(g) = supported(api) else {
        return E_NOTIMPL;
    };
    // SAFETY: the caller's VARIANT.
    let value = unsafe {
        let vt = (v as *const u16).read_unaligned();
        let at = (v as *const u8).add(8);
        match vt {
            VT_I4 | VT_UI4 | VT_INT | VT_UINT => (at as *const u32).read_unaligned(),
            VT_UI8 => (at as *const u64).read_unaligned().min(u32::MAX as u64) as u32,
            _ => return E_INVALIDARG,
        }
    };
    let mut s = unsafe { obj(from_codec(this)) }.state.lock().unwrap();
    if g == CODECAPI_AVEncCommonMeanBitRate {
        s.mean_bitrate = Some(value);
    } else {
        s.gop = Some(value);
    }
    // Applied when the encoder is next created (at the next frame after a type change).
    S_OK
}

unsafe extern "system" fn c_register_for_event(
    _: *mut c_void,
    _: *const GUID,
    _: isize,
) -> HRESULT {
    E_NOTIMPL
}

unsafe extern "system" fn c_unregister_for_event(_: *mut c_void, _: *const GUID) -> HRESULT {
    E_NOTIMPL
}

unsafe extern "system" fn c_set_all_defaults(_: *mut c_void) -> HRESULT {
    E_NOTIMPL
}

unsafe extern "system" fn c_set_value_with_notify(
    _: *mut c_void,
    _: *const GUID,
    _: *const c_void,
    _: *mut *mut GUID,
    _: *mut u32,
) -> HRESULT {
    E_NOTIMPL
}

unsafe extern "system" fn c_set_all_defaults_with_notify(
    _: *mut c_void,
    _: *mut *mut GUID,
    _: *mut u32,
) -> HRESULT {
    E_NOTIMPL
}

unsafe extern "system" fn c_all_settings(_: *mut c_void, _: *mut c_void) -> HRESULT {
    E_NOTIMPL
}

unsafe extern "system" fn c_set_all_settings_with_notify(
    _: *mut c_void,
    _: *mut c_void,
    _: *mut *mut GUID,
    _: *mut u32,
) -> HRESULT {
    E_NOTIMPL
}

/// Sequence headers by encoder settings (a throw-away VideoToolbox session per new combination:
/// SetOutputType with settings seen before costs nothing).
fn cached_header(settings: &abi::CreateEnc) -> Option<Vec<u8>> {
    type Key = (u32, u32, u32, u32, u32, u32);
    static CACHE: Mutex<Vec<(Key, Vec<u8>)>> = Mutex::new(Vec::new());
    let key = (
        settings.width,
        settings.height,
        settings.rate_num,
        settings.rate_den,
        settings.bitrate,
        settings.gop,
    );
    if let Some(h) = CACHE
        .lock()
        .ok()
        .and_then(|c| c.iter().find(|(k, _)| *k == key).map(|(_, h)| h.clone()))
    {
        return Some(h);
    }
    let header = NativeEncoder::new(settings).and_then(|mut e| e.sequence_header())?;
    if let Ok(mut c) = CACHE.lock() {
        if c.len() >= 8 {
            c.remove(0);
        }
        c.push((key, header.clone()));
    }
    Some(header)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_size_matches_windows_for_1080p() {
        assert_eq!(output_size(1920, 1080), 0x3bc400);
        assert_eq!(output_size(MAX_SIDE, MAX_SIDE), 125_829_120);
    }
}

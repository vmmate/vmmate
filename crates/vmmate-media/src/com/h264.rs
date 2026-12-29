//! `CLSID_MSH264DecoderMFT`: the H.264 decoder transform (IMFTransform), on the native
//! VideoToolbox decoder. Behaviour follows Microsoft's documentation of the H.264 Video Decoder
//! MFT, checked against Wine's mf transform tests: type negotiation, MF_E_TRANSFORM_STREAM_CHANGE
//! before the first picture of a new size, display-order output, input sample stamps carried to
//! the pictures (synthesised from the frame rate when the input has none).
//!
//! The same transform decodes HEVC, VP9 and AV1 (codecs lane, 2026-11-03): [`Kind`] picks the
//! input subtypes and the native decoder (abi::CREATE_VIDEO); everything after the input type
//! (output types, stream changes, stamps, zero-copy D3D samples) is shared, and the H.264 path
//! is unchanged.

use super::native::NativeDecoder;
use super::types::{self, Geometry, H264_OUTPUTS};
use crate::abi;
use std::ffi::c_void;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};
use windows::Win32::Foundation::{
    E_FAIL, E_INVALIDARG, E_NOINTERFACE, E_NOTIMPL, E_OUTOFMEMORY, E_POINTER, S_OK,
};
use windows::Win32::Media::MediaFoundation::*;
use windows_core::{GUID, HRESULT, IUnknown, Interface};

const INPUT_FLAGS: u32 = (MFT_INPUT_STREAM_WHOLE_SAMPLES.0
    | MFT_INPUT_STREAM_SINGLE_SAMPLE_PER_BUFFER.0
    | MFT_INPUT_STREAM_FIXED_SAMPLE_SIZE.0) as u32;
const OUTPUT_FLAGS: u32 = (MFT_OUTPUT_STREAM_WHOLE_SAMPLES.0
    | MFT_OUTPUT_STREAM_SINGLE_SAMPLE_PER_BUFFER.0
    | MFT_OUTPUT_STREAM_FIXED_SAMPLE_SIZE.0) as u32;
/// Input stream buffer size Windows reports.
const INPUT_BUFFER_SIZE: u32 = 0x1000;
/// The frame rate outputs assume when neither the types nor the stream give one (29.97).
const DEFAULT_RATE: (u32, u32) = (30000, 1001);
/// Decoded pictures that may wait before ProcessInput returns MF_E_NOTACCEPTING.
const MAX_QUEUED: u32 = 2;

struct State {
    input: Option<IMFMediaType>,
    output: Option<IMFMediaType>,
    dec: Option<NativeDecoder>,
    geometry: Geometry,
    /// The stream's own format has been announced (first STREAM_CHANGE done).
    known: bool,
    /// The output subtype changed after the stream was known: announce once more.
    change_pending: bool,
    /// Where synthesised timestamps continue.
    next_time: i64,
    low_latency: bool,
    /// The D3D manager (MFT_MESSAGE_SET_D3D_MANAGER): the MFT then provides its samples, as
    /// textures over the decoder's surfaces when vmmate-d3d can import them (zerocopy.rs), else
    /// in system memory.
    d3d: Option<super::zerocopy::D3dManager>,
    /// The sample provided last (kept until the next one: like Windows' sample pool, two
    /// consecutive outputs are never the same object).
    last_sample: Option<IMFSample>,
}

/// The codec a decoder object takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    H264,
    Hevc,
    Vp9,
    Av1,
}

/// vmmate's AV1 decoder class (Windows' AV1 Video Extension's MFT is a Store package's private
/// class: an ID of our own avoids posing as it).
pub const CLSID_VMMATE_AV1_DECODER: GUID = GUID::from_u128(0x5c4e2b47_3a1f_4f8e_9d6b_2a7c1e0f4b93);

impl Kind {
    /// The input subtypes (also the MFT registration's input types).
    pub fn inputs(self) -> &'static [GUID] {
        match self {
            Kind::H264 => &[MFVideoFormat_H264, MFVideoFormat_H264_ES],
            Kind::Hevc => &[MFVideoFormat_HEVC, MFVideoFormat_HEVC_ES],
            // Windows' VPx decoder also takes VP8: the built-in decoder, behind the gaps switch
            Kind::Vp9 if crate::gaps() => &[MFVideoFormat_VP90, MFVideoFormat_VP80],
            Kind::Vp9 => &[MFVideoFormat_VP90],
            Kind::Av1 => &[MFVideoFormat_AV1],
        }
    }
    fn native(self, subtype: Option<GUID>) -> u32 {
        match self {
            Kind::Vp9 if subtype == Some(MFVideoFormat_VP80) => abi::VIDEO_VP8,
            Kind::H264 => 0, // not used: H.264 has its own CREATE_H264
            Kind::Hevc => abi::VIDEO_HEVC,
            Kind::Vp9 => abi::VIDEO_VP9,
            Kind::Av1 => abi::VIDEO_AV1,
        }
    }
}

#[repr(C)]
pub struct Mft {
    vtbl: &'static TransformVtbl,
    refs: AtomicU32,
    kind: Kind,
    attributes: IMFAttributes,
    output_attributes: IMFAttributes,
    state: Mutex<State>,
}

type Ptr = *mut Mft;

#[repr(C)]
#[allow(clippy::type_complexity)]
struct TransformVtbl {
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

static VTBL: TransformVtbl = TransformVtbl {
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
    unsafe { MFCreateAttributes(&mut a, 8)? };
    a.ok_or_else(|| E_OUTOFMEMORY.into())
}

/// Creates a decoder and returns `iid` on it.
///
/// # Safety
/// `out` is writable.
pub unsafe fn create(iid: &GUID, out: *mut *mut c_void) -> HRESULT {
    unsafe { create_kind(Kind::H264, iid, out) }
}

/// Creates a decoder for `kind` and returns `iid` on it.
///
/// # Safety
/// `out` is writable.
pub unsafe fn create_kind(kind: Kind, iid: &GUID, out: *mut *mut c_void) -> HRESULT {
    let build = || -> windows_core::Result<Box<Mft>> {
        let attributes = new_attributes()?;
        // SAFETY: COM calls on a new attribute store.
        unsafe {
            attributes.SetUINT32(&MF_LOW_LATENCY, 0)?;
            attributes.SetUINT32(&MF_SA_D3D_AWARE, 1)?;
            attributes.SetUINT32(&MF_SA_D3D11_AWARE, 1)?;
            attributes.SetUINT32(&MFT_DECODER_EXPOSE_OUTPUT_TYPES_IN_NATIVE_ORDER, 0)?;
            if kind == Kind::H264 {
                attributes.SetUINT32(&CODECAPI_AVDecVideoAcceleration_H264, 1)?;
            }
        }
        Ok(Box::new(Mft {
            vtbl: &VTBL,
            refs: AtomicU32::new(1),
            kind,
            attributes,
            output_attributes: new_attributes()?,
            state: Mutex::new(State {
                input: None,
                output: None,
                dec: None,
                geometry: Geometry::default(),
                known: false,
                change_pending: false,
                next_time: 0,
                low_latency: false,
                d3d: None,
                last_sample: None,
            }),
        }))
    };
    let obj = match build() {
        Ok(b) => Box::into_raw(b),
        Err(e) => return e.code(),
    };
    // SAFETY: obj is a live object with one reference, which the QI result replaces.
    unsafe {
        let hr = query_interface(obj, iid, out);
        release(obj);
        hr
    }
}

/// # Safety
/// `this` is a live object (a COM call on it).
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
        // SAFETY: the last reference: the Box from create() is dropped exactly once.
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

unsafe extern "system" fn get_stream_count(_: Ptr, inputs: *mut u32, outputs: *mut u32) -> HRESULT {
    if inputs.is_null() || outputs.is_null() {
        return E_POINTER;
    }
    // SAFETY: checked pointers.
    unsafe { (*inputs, *outputs) = (1, 1) };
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
    unsafe {
        *info = MFT_INPUT_STREAM_INFO {
            hnsMaxLatency: 0,
            dwFlags: INPUT_FLAGS,
            cbSize: INPUT_BUFFER_SIZE,
            cbMaxLookahead: 0,
            cbAlignment: 0,
        };
    }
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
    let s = unsafe { obj(this) }.state.lock().unwrap();
    let g = s.geometry;
    // SAFETY: checked pointer.
    unsafe {
        *info = MFT_OUTPUT_STREAM_INFO {
            dwFlags: OUTPUT_FLAGS
                | if s.d3d.is_some() {
                    MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32
                } else {
                    0
                },
            // The largest layout (YUY2: 2 bytes per pixel).
            cbSize: g.width * g.height * 2,
            cbAlignment: 0,
        };
    }
    S_OK
}

unsafe fn give<T: Interface>(i: &T, out: *mut *mut c_void) -> HRESULT {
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
    if id != 0 {
        return MF_E_INVALIDSTREAMNUMBER;
    }
    unsafe { give(&obj(this).output_attributes, out) }
}

unsafe extern "system" fn delete_input_stream(_: Ptr, _: u32) -> HRESULT {
    E_NOTIMPL
}

unsafe extern "system" fn add_input_streams(_: Ptr, _: u32, _: *const u32) -> HRESULT {
    E_NOTIMPL
}

unsafe fn give_type(r: windows_core::Result<IMFMediaType>, out: *mut *mut c_void) -> HRESULT {
    match r {
        // SAFETY: out was checked by the caller.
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
    let Some(&subtype) = unsafe { obj(this) }.kind.inputs().get(index as usize) else {
        return MF_E_NO_MORE_TYPES;
    };
    unsafe { give_type(types::bare(&MFMediaType_Video, &subtype), out) }
}

impl State {
    /// The frame rate output types announce: the output type's, else the input type's, else the
    /// default.
    fn rate(&self) -> (u32, u32) {
        let from = |t: &Option<IMFMediaType>| {
            t.as_ref()
                .and_then(|t| types::ratio(t, &MF_MT_FRAME_RATE))
                .filter(|r| r.0 != 0 && r.1 != 0)
        };
        // Before the stream is known the enumeration keeps the input type's rate even after an
        // output type is set; afterwards it carries the output type's.
        let output = if self.known { from(&self.output) } else { None };
        output.or_else(|| from(&self.input)).unwrap_or(DEFAULT_RATE)
    }

    /// The duration of a picture without one: from the input type's frame rate, else the
    /// stream's, else 29.97 fps (100 ns units, rounded).
    fn frame_duration(&self, stream_rate: (u32, u32)) -> i64 {
        let input = self
            .input
            .as_ref()
            .and_then(|t| types::ratio(t, &MF_MT_FRAME_RATE));
        let (n, d) = input
            .filter(|r| r.0 != 0 && r.1 != 0)
            .or_else(|| (stream_rate.0 != 0 && stream_rate.1 != 0).then_some(stream_rate))
            .unwrap_or(DEFAULT_RATE);
        ((10_000_000u64 * d as u64 + n as u64 / 2) / n as u64) as i64
    }

    fn sync_low_latency(&mut self, attributes: &IMFAttributes) {
        let on = types::u32_of(attributes, &MF_LOW_LATENCY).unwrap_or(0) != 0;
        if on != self.low_latency {
            self.low_latency = on;
            if let Some(d) = self.dec.as_mut() {
                d.set_low_latency(on);
            }
        }
    }
}

fn geometry_of(f: &abi::Format) -> Geometry {
    Geometry {
        width: f.coded_width,
        height: f.coded_height,
        aperture: Some((f.crop_x, f.crop_y, f.crop_width, f.crop_height)),
        sar: (f.sar_num.max(1), f.sar_den.max(1)),
        colour: Some(types::mf_colour(
            f.full_range != 0,
            f.primaries,
            f.transfer,
            f.matrix,
        )),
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
    let s = unsafe { obj(this) }.state.lock().unwrap();
    if s.input.is_none() {
        return MF_E_TRANSFORM_TYPE_NOT_SET;
    }
    let Some((subtype, layout)) = H264_OUTPUTS.get(index as usize) else {
        return MF_E_NO_MORE_TYPES;
    };
    unsafe {
        give_type(
            types::video_output(subtype, *layout, &s.geometry, s.rate()),
            out,
        )
    }
}

/// MF_MT_MPEG_SEQUENCE_HEADER as Annex B, if the type has a usable one.
fn sequence_header(t: &IMFMediaType) -> Option<Vec<u8>> {
    // SAFETY: COM calls on a live interface into a buffer of the reported size.
    unsafe {
        let n = t.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER).ok()? as usize;
        if n == 0 || n > 1 << 16 {
            return None;
        }
        let mut blob = vec![0u8; n];
        t.GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut blob, None)
            .ok()?;
        crate::h264::sequence_header_to_annexb(&blob)
    }
}

/// MF_MT_USER_DATA (the configuration record a demultiplexer copies: vpcC, av1C), bounded.
fn user_data(t: &IMFMediaType) -> Option<Vec<u8>> {
    // SAFETY: COM calls on a live interface into a buffer of the reported size.
    unsafe {
        let n = t.GetBlobSize(&MF_MT_USER_DATA).ok()? as usize;
        if n == 0 || n as u64 > abi::MAX_VIDEO_CONFIG {
            return None;
        }
        let mut blob = vec![0u8; n];
        t.GetBlob(&MF_MT_USER_DATA, &mut blob, None).ok()?;
        Some(blob)
    }
}

/// Validates an input type; Ok(frame size) when acceptable.
fn check_input(kind: Kind, t: &IMFMediaType) -> Result<Option<(u32, u32)>, HRESULT> {
    if types::guid(t, &MF_MT_MAJOR_TYPE) != Some(MFMediaType_Video) {
        return Err(MF_E_INVALIDMEDIATYPE);
    }
    match types::guid(t, &MF_MT_SUBTYPE) {
        Some(s) if kind.inputs().contains(&s) => {}
        _ => return Err(MF_E_INVALIDMEDIATYPE),
    }
    // Profiles VideoToolbox does not decode (eAVEncH264VProfile: High 10, 4:2:2, 4:4:4).
    if kind == Kind::H264
        && let Some(p) = types::u32_of(t, &MF_MT_MPEG2_PROFILE)
        && matches!(p, 110 | 122 | 244 | 44)
    {
        return Err(MF_E_INVALIDMEDIATYPE);
    }
    match types::ratio(t, &MF_MT_FRAME_SIZE) {
        // H.264's largest frame is 16384 x 16384 (pic_width_in_mbs <= 1024 in this decoder).
        Some((w, h)) if w > 16384 || h > 16384 => Err(MF_E_INVALIDMEDIATYPE),
        size => Ok(size.filter(|s| s.0 != 0 && s.1 != 0)),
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
    let o = unsafe { obj(this) };
    let mut s = o.state.lock().unwrap();
    // SAFETY: a borrowed interface pointer from the caller.
    let Some(t) = (unsafe { IMFMediaType::from_raw_borrowed(&ty) }) else {
        if flags & MFT_SET_TYPE_TEST_ONLY.0 as u32 == 0 {
            s.input = None;
            s.output = None;
            s.dec = None;
            s.known = false;
            s.geometry = Geometry::default();
        }
        return S_OK;
    };
    let size = match check_input(o.kind, t) {
        Ok(size) => size,
        Err(hr) => return hr,
    };
    if flags & MFT_SET_TYPE_TEST_ONLY.0 as u32 != 0 {
        return S_OK;
    }
    let copy = match types::copy(t) {
        Ok(c) => c,
        Err(e) => return e.code(),
    };
    match s.dec.as_mut() {
        Some(d) => {
            d.flush();
            d.set_low_latency(false); // sync_low_latency below starts from "off"
        }
        None if o.kind == Kind::H264 => match NativeDecoder::new_h264() {
            Some(d) => s.dec = Some(d),
            None => return E_FAIL,
        },
        None => {}
    }
    if o.kind != Kind::H264 {
        // a decoder per input type: VP9/AV1 configuration records come with the type
        s.dec = None;
        let config = user_data(t).unwrap_or_default();
        match NativeDecoder::new_video(
            o.kind.native(types::guid(t, &MF_MT_SUBTYPE)),
            &config,
            size.unwrap_or((0, 0)),
        ) {
            Some(d) => s.dec = Some(d),
            None => return MF_E_INVALIDMEDIATYPE,
        }
    }
    // Parameter sets carried in the type (demuxers that strip them from the samples).
    if o.kind == Kind::H264
        && let Some(header) = sequence_header(t)
        && let Some(d) = s.dec.as_mut()
    {
        // Drain ends the header's last NAL unit (the PPS) so a flush before the first sample
        // cannot drop it; the decoder was just flushed, so nothing else is pending.
        if d.push(&header, None) == abi::E_UNSUPPORTED || d.drain() == abi::E_UNSUPPORTED {
            d.flush();
            return MF_E_INVALIDMEDIATYPE;
        }
    }
    s.input = Some(copy);
    s.output = None;
    s.known = false;
    s.change_pending = false;
    s.next_time = 0;
    s.geometry = Geometry::default();
    if let Some((w, h)) = size {
        s.geometry.width = w;
        s.geometry.height = h;
    }
    s.low_latency = false;
    s.sync_low_latency(&o.attributes);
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
    let mut s = unsafe { obj(this) }.state.lock().unwrap();
    if s.input.is_none() {
        return MF_E_TRANSFORM_TYPE_NOT_SET;
    }
    // SAFETY: a borrowed interface pointer from the caller.
    let Some(t) = (unsafe { IMFMediaType::from_raw_borrowed(&ty) }) else {
        if flags & MFT_SET_TYPE_TEST_ONLY.0 as u32 == 0 {
            s.output = None;
        }
        return S_OK;
    };
    if types::guid(t, &MF_MT_MAJOR_TYPE) != Some(MFMediaType_Video) {
        return MF_E_INVALIDMEDIATYPE;
    }
    let Some(subtype) = types::guid(t, &MF_MT_SUBTYPE).filter(|g| types::layout_of(g).is_some())
    else {
        return MF_E_INVALIDMEDIATYPE;
    };
    if types::ratio(t, &MF_MT_FRAME_SIZE) != Some((s.geometry.width, s.geometry.height)) {
        return MF_E_INVALIDMEDIATYPE;
    }
    if flags & MFT_SET_TYPE_TEST_ONLY.0 as u32 != 0 {
        return S_OK;
    }
    // Windows keeps the caller's type (a reference, not a copy) as the current output type.
    let copy = t.clone();
    let previous = s
        .output
        .as_ref()
        .and_then(|o| types::guid(o, &MF_MT_SUBTYPE));
    if s.known && previous.is_some_and(|p| p != subtype) {
        s.change_pending = true;
    }
    s.output = Some(copy);
    S_OK
}

unsafe extern "system" fn get_input_current_type(
    this: Ptr,
    id: u32,
    out: *mut *mut c_void,
) -> HRESULT {
    if id != 0 {
        return MF_E_INVALIDSTREAMNUMBER;
    }
    if out.is_null() {
        return E_POINTER;
    }
    let s = unsafe { obj(this) }.state.lock().unwrap();
    match &s.input {
        Some(t) => unsafe { give_type(types::copy(t), out) },
        None => MF_E_TRANSFORM_TYPE_NOT_SET,
    }
}

unsafe extern "system" fn get_output_current_type(
    this: Ptr,
    id: u32,
    out: *mut *mut c_void,
) -> HRESULT {
    if id != 0 {
        return MF_E_INVALIDSTREAMNUMBER;
    }
    if out.is_null() {
        return E_POINTER;
    }
    let s = unsafe { obj(this) }.state.lock().unwrap();
    match &s.output {
        Some(t) => unsafe { give_type(types::copy(t), out) },
        None => MF_E_TRANSFORM_TYPE_NOT_SET,
    }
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
    unsafe { *flags = MFT_INPUT_STATUS_ACCEPT_DATA.0 as u32 };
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
    let ready = s.dec.as_mut().and_then(|d| d.peek()).is_some();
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

unsafe extern "system" fn process_message(
    this: Ptr,
    msg: MFT_MESSAGE_TYPE,
    param: usize,
) -> HRESULT {
    let mut s = unsafe { obj(this) }.state.lock().unwrap();
    match msg {
        MFT_MESSAGE_COMMAND_FLUSH => {
            if let Some(d) = s.dec.as_mut() {
                d.flush();
            }
            S_OK
        }
        MFT_MESSAGE_COMMAND_DRAIN => {
            if let Some(d) = s.dec.as_mut() {
                d.drain();
            }
            S_OK
        }
        MFT_MESSAGE_SET_D3D_MANAGER => {
            if param == 0 {
                s.d3d = None;
                s.last_sample = None;
                return S_OK;
            }
            // SAFETY: the message's parameter is an IUnknown pointer.
            match unsafe { super::zerocopy::D3dManager::from_param(param) } {
                Ok(m) => {
                    s.d3d = Some(m);
                    S_OK
                }
                Err(hr) => hr,
            }
        }
        _ => S_OK,
    }
}

/// Copies an input sample's bytes into the decoder.
unsafe fn feed(dec: &mut NativeDecoder, sample: &IMFSample) -> HRESULT {
    // SAFETY: COM calls on live interfaces; the buffer stays locked while its bytes are read.
    unsafe {
        let time = sample.GetSampleTime().ok();
        let duration = sample.GetSampleDuration().unwrap_or(0);
        let buffer = match sample.ConvertToContiguousBuffer() {
            Ok(b) => b,
            Err(e) => return e.code(),
        };
        let mut data = std::ptr::null_mut();
        let mut len = 0u32;
        if let Err(e) = buffer.Lock(&mut data, None, Some(&mut len)) {
            return e.code();
        }
        let bytes = if data.is_null() {
            &[][..]
        } else {
            std::slice::from_raw_parts(data, len as usize)
        };
        let st = dec.push(bytes, time.map(|t| (t, duration)));
        let _ = buffer.Unlock();
        match st {
            abi::OK => S_OK,
            abi::E_UNSUPPORTED => MF_E_INVALIDMEDIATYPE,
            _ => E_FAIL,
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
    if s.input.is_none() {
        return MF_E_TRANSFORM_TYPE_NOT_SET;
    }
    // SAFETY: a borrowed interface pointer from the caller.
    let Some(sample) = (unsafe { IMFSample::from_raw_borrowed(&sample) }) else {
        return E_POINTER;
    };
    s.sync_low_latency(&o.attributes);
    let Some(dec) = s.dec.as_mut() else {
        return E_FAIL;
    };
    if dec.peek().is_some_and(|p| p.queued >= MAX_QUEUED) {
        return MF_E_NOTACCEPTING;
    }
    unsafe { feed(dec, sample) }
}

/// Writes the next picture into the caller's sample.
unsafe fn deliver(s: &mut State, peek: &abi::Peek, sample: &IMFSample) -> HRESULT {
    let Some(output) = s.output.as_ref() else {
        return MF_E_TRANSFORM_TYPE_NOT_SET;
    };
    let Some(layout) = types::guid(output, &MF_MT_SUBTYPE).and_then(|g| types::layout_of(&g))
    else {
        return MF_E_TRANSFORM_TYPE_NOT_SET;
    };
    let g = s.geometry;
    let pitch = layout.min_pitch(g.width as usize);
    let rows = g.height as usize;
    let need = layout.frame_bytes(pitch, rows);
    let (ax, ay) = g.aperture.map_or((0, 0), |a| (a.0, a.1));
    let duration = if peek.duration > 0 {
        peek.duration
    } else {
        s.frame_duration((peek.format.rate_num, peek.format.rate_den))
    };
    let time = if peek.has_time != 0 {
        peek.time
    } else {
        s.next_time
    };
    let Some(dec) = s.dec.as_mut() else {
        return E_FAIL;
    };
    // SAFETY: COM calls on live interfaces; the buffer stays locked while the native side writes
    // into it, bounded by its maximum length.
    unsafe {
        let buffer = match sample.GetBufferCount() {
            Ok(1) => sample.GetBufferByIndex(0),
            _ => sample.ConvertToContiguousBuffer(),
        };
        let buffer = match buffer {
            Ok(b) => b,
            Err(e) => return e.code(),
        };
        let mut data = std::ptr::null_mut();
        let mut max = 0u32;
        if let Err(e) = buffer.Lock(&mut data, Some(&mut max), None) {
            return e.code();
        }
        if (max as usize) < need || data.is_null() {
            let _ = buffer.Unlock();
            return MF_E_BUFFERTOOSMALL;
        }
        let dst = std::slice::from_raw_parts_mut(data, need);
        let st = dec.pop(Some(dst), layout as u32, pitch as u32, rows as u32, ax, ay);
        let _ = buffer.Unlock();
        if st != abi::OK {
            // A picture that cannot be written into this frame layout would fail the same way on
            // every retry: drop it so the stream goes on.
            if st == abi::E_ARGS {
                dec.pop(None, 0, 0, 0, 0, 0);
            }
            return E_FAIL;
        }
        let _ = buffer.SetCurrentLength(need as u32);
        let _ = sample.SetSampleTime(time);
        let _ = sample.SetSampleDuration(duration);
        let _ = sample.SetUINT32(&MFSampleExtension_CleanPoint, 1);
    }
    s.next_time = time.saturating_add(duration);
    S_OK
}

/// A system-memory sample for one output picture (the D3D path's fallback).
unsafe fn memory_sample(s: &State) -> windows_core::Result<IMFSample> {
    let g = s.geometry;
    // NV12 or any output layout: at most 2 bytes per pixel
    let size = g.width.saturating_mul(g.height).saturating_mul(2);
    // SAFETY: plain MF calls on new objects.
    unsafe {
        let sample = MFCreateSample()?;
        sample.AddBuffer(&MFCreateMemoryBuffer(size)?)?;
        Ok(sample)
    }
}

/// Time, duration and clean point of an output sample (as `deliver` sets them).
unsafe fn stamp(s: &mut State, peek: &abi::Peek, sample: &IMFSample) {
    let duration = if peek.duration > 0 {
        peek.duration
    } else {
        s.frame_duration((peek.format.rate_num, peek.format.rate_den))
    };
    let time = if peek.has_time != 0 {
        peek.time
    } else {
        s.next_time
    };
    // SAFETY: COM calls on a live sample.
    unsafe {
        let _ = sample.SetSampleTime(time);
        let _ = sample.SetSampleDuration(duration);
        let _ = sample.SetUINT32(&MFSampleExtension_CleanPoint, 1);
    }
    s.next_time = time.saturating_add(duration);
}

unsafe extern "system" fn process_output(
    this: Ptr,
    flags: u32,
    count: u32,
    buffers: *mut MFT_OUTPUT_DATA_BUFFER,
    status: *mut u32,
) -> HRESULT {
    if count != 1 || buffers.is_null() || status.is_null() {
        return E_INVALIDARG;
    }
    if flags != 0 {
        return E_INVALIDARG;
    }
    // SAFETY: the caller's array of `count` (1) buffers and its status word.
    let (buf, status) = unsafe { (&mut *buffers, &mut *status) };
    *status = 0;
    buf.dwStatus = 0;
    let mut s = unsafe { obj(this) }.state.lock().unwrap();
    if s.input.is_none() || s.output.is_none() {
        return MF_E_TRANSFORM_TYPE_NOT_SET;
    }
    // With no picture ready, the access units being decoded are waited for before answering
    // "need more input": every picture the input so far yields comes out before the caller sends
    // more, as from Windows' decoder (a caller counting outputs between inputs, like Wine's
    // test_h264_decoder_concat_streams, must not see them arrive in bursts as the hardware
    // finishes). Decoding overlaps within one input's pictures (several access units per
    // sample), not across inputs.
    let Some(peek) = s
        .dec
        .as_mut()
        .map(|d| d.peek_wait(true))
        .filter(|p| p.available != 0)
    else {
        return MF_E_TRANSFORM_NEED_MORE_INPUT;
    };
    let g = geometry_of(&peek.format);
    if !s.known || g != s.geometry || s.change_pending {
        s.known = true;
        s.change_pending = false;
        s.geometry = g;
        buf.dwStatus = MFT_OUTPUT_DATA_BUFFER_FORMAT_CHANGE.0 as u32;
        *status = MFT_PROCESS_OUTPUT_STATUS_NEW_STREAMS.0 as u32;
        return MF_E_TRANSFORM_STREAM_CHANGE;
    }
    if buf.pSample.is_none() && s.d3d.is_some() {
        // MFT_OUTPUT_STREAM_PROVIDES_SAMPLES: a texture over the picture's surface when it can
        // be imported, else a system-memory sample the picture is copied into.
        let (w, h) = (s.geometry.width, s.geometry.height);
        let st = &mut *s;
        let zero = match (st.d3d.as_mut(), st.dec.as_mut()) {
            (Some(m), Some(d)) => m.sample(d, w, h),
            _ => None,
        };
        let sample = match zero {
            Some(sample) => {
                // the picture is in the texture now: take it off the decoder's queue
                if let Some(d) = s.dec.as_mut() {
                    d.pop(None, 0, 0, 0, 0, 0);
                }
                unsafe { stamp(&mut s, &peek, &sample) };
                sample
            }
            None => {
                let sample = match unsafe { memory_sample(&s) } {
                    Ok(x) => x,
                    Err(e) => return e.code(),
                };
                let hr = unsafe { deliver(&mut s, &peek, &sample) };
                if hr != S_OK {
                    return hr;
                }
                sample
            }
        };
        buf.pSample = std::mem::ManuallyDrop::new(Some(sample.clone()));
        s.last_sample = Some(sample);
        return S_OK;
    }
    // The caller provides samples.
    let Some(sample) = (*buf.pSample).as_ref() else {
        return E_INVALIDARG;
    };
    unsafe { deliver(&mut s, &peek, sample) }
}

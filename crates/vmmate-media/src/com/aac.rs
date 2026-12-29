//! `CLSID_MSAACDecMFT`: the AAC decoder transform (IMFTransform) on the native AudioToolbox
//! decoder. Behaviour from Microsoft's documentation of the AAC Decoder MFT, checked against
//! Wine's mf transform tests: it holds one input sample at a time (MF_E_NOTACCEPTING until its
//! output is taken), decodes raw AAC (payload type 0), ADTS (payload type 1, MFAudioFormat_ADTS)
//! to 32-bit float or 16-bit PCM in WAVE channel order, the stream's channels or a stereo
//! downmix.
//!
//! The same transform is `CLSID_MSOpusDecoder` ([`Kind::Opus`]): MFAudioFormat_Opus packets (one
//! per sample, the OpusHead in MF_MT_USER_DATA as WebM's CodecPrivate) to 48 kHz float or PCM,
//! mono or stereo, on AudioToolbox's Opus decoder; and `CLSID_VMMATE_VORBIS_DECODER`
//! ([`Kind::Vorbis`]): Vorbis packets (one per sample, the Matroska CodecPrivate's three headers in
//! MF_MT_USER_DATA) to float or PCM at the stream's rate, mono or stereo (surround downmixed), on
//! the native library's lewton decoder (`crate::vorbis`).
//!
//! Opus and Vorbis output before time 0 is priming (the demultiplexer shifts Opus by its codec
//! delay, `mkv::priming`): it is dropped and the rest stamped from 0.

use super::native::NativeAac;
use super::types;
use crate::aac::{self, AudioConfig};
use crate::opus;
use std::ffi::c_void;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};
use windows::Win32::Foundation::{
    E_FAIL, E_INVALIDARG, E_NOINTERFACE, E_NOTIMPL, E_OUTOFMEMORY, E_POINTER, S_OK,
};
use windows::Win32::Media::MediaFoundation::*;
use windows_core::{GUID, HRESULT, IUnknown, Interface};

/// WAVE_FORMAT_RAW_AAC1 (0x00FF) as a media subtype.
pub const MF_AUDIO_FORMAT_RAW_AAC1: GUID = GUID::from_u128(0x000000ff_0000_0010_8000_00aa00389b71);

/// The decoder's input subtypes (MFTRegister) and output subtypes, in Windows' order.
pub const INPUTS: [GUID; 3] = [
    MFAudioFormat_AAC,
    MF_AUDIO_FORMAT_RAW_AAC1,
    MFAudioFormat_ADTS,
];
pub const OUTPUTS: [GUID; 2] = [MFAudioFormat_Float, MFAudioFormat_PCM];

/// MFAudioFormat_Opus (WAVE_FORMAT_OPUS 0x704F as a media subtype).
pub const MF_AUDIO_FORMAT_OPUS: GUID = GUID::from_u128(0x0000704f_0000_0010_8000_00aa00389b71);
/// CLSID_MSOpusDecoder (Windows' Opus decoder MFT, msopusdec.dll).
pub const CLSID_MS_OPUS_DECODER: GUID = GUID::from_u128(0x63e17c10_2d43_4c42_8fe3_8d8b63e46a6a);
pub const OPUS_INPUTS: [GUID; 1] = [MF_AUDIO_FORMAT_OPUS];

/// WAVE_FORMAT_OGG_VORBIS_MODE_3_PLUS (0x6771) as a media subtype: what a Matroska Vorbis
/// track's WAVEFORMATEX becomes (`mkv::WAVE_FORMAT_VORBIS`).
pub const MF_AUDIO_FORMAT_VORBIS_TAG: GUID =
    GUID::from_u128(0x00006771_0000_0010_8000_00aa00389b71);
/// MFAudioFormat_Vorbis (mfapi.h, Windows 10).
pub const MF_AUDIO_FORMAT_VORBIS: GUID = GUID::from_u128(0x8d2fd10b_5841_4a6b_8905_588fec1aded9);
/// vmmate's Vorbis decoder transform (Windows ships none of its own).
pub const CLSID_VMMATE_VORBIS_DECODER: GUID =
    GUID::from_u128(0x77b940af_d172_4747_9376_1abb2ba4287d);
pub const VORBIS_INPUTS: [GUID; 2] = [MF_AUDIO_FORMAT_VORBIS_TAG, MF_AUDIO_FORMAT_VORBIS];

/// Which codec a transform decodes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Aac,
    Opus,
    Vorbis,
}

const OUTPUT_BUFFER: u32 = 0xc000;
const MAX_CHANNELS: u32 = 6;

#[derive(Clone)]
struct Input {
    ty: IMFMediaType,
    /// The AudioSpecificConfig (None for ADTS until the first frame header).
    config: Option<AudioConfig>,
    rate: u32,
    /// Channels the outputs offer first (the type's, 2 when it has none or 0).
    channels: u32,
    adts: bool,
    /// Opus: the OpusHead (the type's, or one made from its channel count).
    opus: Option<Vec<u8>>,
    /// Vorbis: the CodecPrivate (the three headers; shared: `Input` is cloned per sample).
    vorbis: Option<std::sync::Arc<[u8]>>,
}

/// What a native decoder was made for: (channels, float, AudioSpecificConfig).
type DecoderKey = (u32, u32, Vec<u8>);

struct State {
    input: Option<Input>,
    output: Option<IMFMediaType>,
    held: Option<IMFSample>,
    dec: Option<(NativeAac, DecoderKey)>,
    next_time: i64,
}

#[repr(C)]
pub struct Mft {
    vtbl: &'static Vtbl,
    refs: AtomicU32,
    kind: Kind,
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

/// Creates a decoder and returns `iid` on it.
///
/// # Safety
/// `out` is writable.
pub unsafe fn create(iid: &GUID, out: *mut *mut c_void) -> HRESULT {
    // SAFETY: as documented.
    unsafe { create_kind(Kind::Aac, iid, out) }
}

/// Creates a decoder of `kind` and returns `iid` on it.
///
/// # Safety
/// `out` is writable.
pub unsafe fn create_kind(kind: Kind, iid: &GUID, out: *mut *mut c_void) -> HRESULT {
    let mut a = None;
    // SAFETY: out-pointer to a local.
    if let Err(e) = unsafe { MFCreateAttributes(&mut a, 1) } {
        return e.code();
    }
    let Some(attributes) = a else {
        return E_OUTOFMEMORY;
    };
    let obj = Box::into_raw(Box::new(Mft {
        vtbl: &VTBL,
        refs: AtomicU32::new(1),
        kind,
        attributes,
        state: Mutex::new(State {
            input: None,
            output: None,
            held: None,
            dec: None,
            next_time: 0,
        }),
    }));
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
    let flags = MFT_INPUT_STREAM_WHOLE_SAMPLES.0
        | MFT_INPUT_STREAM_SINGLE_SAMPLE_PER_BUFFER.0
        | MFT_INPUT_STREAM_FIXED_SAMPLE_SIZE.0
        | MFT_INPUT_STREAM_HOLDS_BUFFERS.0;
    // SAFETY: checked pointer.
    unsafe {
        *info = MFT_INPUT_STREAM_INFO {
            hnsMaxLatency: 0,
            dwFlags: flags as u32,
            cbSize: 0,
            cbMaxLookahead: 0,
            cbAlignment: 0,
        }
    };
    S_OK
}

unsafe extern "system" fn get_output_stream_info(
    _: Ptr,
    id: u32,
    info: *mut MFT_OUTPUT_STREAM_INFO,
) -> HRESULT {
    if id != 0 {
        return MF_E_INVALIDSTREAMNUMBER;
    }
    if info.is_null() {
        return E_POINTER;
    }
    // SAFETY: checked pointer.
    unsafe {
        *info = MFT_OUTPUT_STREAM_INFO {
            dwFlags: MFT_OUTPUT_STREAM_WHOLE_SAMPLES.0 as u32,
            cbSize: OUTPUT_BUFFER,
            cbAlignment: 0,
        }
    };
    S_OK
}

unsafe extern "system" fn get_attributes(this: Ptr, out: *mut *mut c_void) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }
    // SAFETY: out checked; the clone's reference goes to the caller.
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

fn audio_type(
    subtype: &GUID,
    f: impl FnOnce(&IMFMediaType) -> windows_core::Result<()>,
) -> windows_core::Result<IMFMediaType> {
    // SAFETY: COM calls on a new media type.
    unsafe {
        let t = MFCreateMediaType()?;
        t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
        t.SetGUID(&MF_MT_SUBTYPE, subtype)?;
        f(&t)?;
        Ok(t)
    }
}

/// HEAACWAVEINFO's tail (payload type, profile-level indication, struct type 0, reserved) and an
/// AudioSpecificConfig: the MF_MT_USER_DATA an MFAudioFormat_AAC type carries.
fn heaac_user_data(payload: u16, config: &AudioConfig) -> Vec<u8> {
    let mut v = vec![0u8; aac::HEAAC_INFO_LEN];
    v[..2].copy_from_slice(&payload.to_le_bytes());
    v.extend_from_slice(&config.raw);
    v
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
    // SAFETY: `this` is a live transform (the COM caller holds a reference).
    let kind = unsafe { obj(this) }.kind;
    if kind == Kind::Vorbis {
        // no type without the stream's headers: the source's own type is the one to set
        return MF_E_NO_MORE_TYPES;
    }
    if kind == Kind::Opus {
        if index != 0 {
            return MF_E_NO_MORE_TYPES;
        }
        let r = audio_type(&MF_AUDIO_FORMAT_OPUS, |t| {
            // SAFETY: COM calls on the new type.
            unsafe {
                t.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, 2)?;
                t.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, opus::RATE)?;
                Ok(())
            }
        });
        return match r {
            // SAFETY: out checked.
            Ok(t) => unsafe {
                *out = t.into_raw();
                S_OK
            },
            Err(e) => e.code(),
        };
    }
    // (subtype, payload type for MFAudioFormat_AAC)
    let (subtype, payload) = match index {
        0 => (MFAudioFormat_AAC, Some(0)),
        1 => (MF_AUDIO_FORMAT_RAW_AAC1, None),
        2 => (MFAudioFormat_AAC, Some(1)),
        3 => (MFAudioFormat_AAC, Some(3)),
        4 => (MFAudioFormat_ADTS, None),
        _ => return MF_E_NO_MORE_TYPES,
    };
    let config = AudioConfig::make(2, 48000, 6);
    let r = audio_type(&subtype, |t| {
        // SAFETY: COM calls on the new type.
        unsafe {
            t.SetUINT32(&MF_MT_AUDIO_PREFER_WAVEFORMATEX, 1)?;
            t.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 32)?;
            t.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, 6)?;
            t.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, 24)?;
            t.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, 48000)?;
            t.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, 1_152_000)?;
            if let (Some(p), Some(c)) = (payload, &config) {
                t.SetUINT32(&MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION, 0)?;
                t.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, p)?;
                t.SetBlob(&MF_MT_USER_DATA, &heaac_user_data(p as u16, c))?;
            }
            Ok(())
        }
    });
    match r {
        // SAFETY: out checked.
        Ok(t) => unsafe {
            *out = t.into_raw();
            S_OK
        },
        Err(e) => e.code(),
    }
}

fn blob(t: &IMFMediaType, key: &GUID) -> Option<Vec<u8>> {
    // SAFETY: COM calls into a buffer of the reported size.
    unsafe {
        let n = t.GetBlobSize(key).ok()? as usize;
        if n > 4096 {
            return None;
        }
        let mut v = vec![0u8; n];
        t.GetBlob(key, &mut v, None).ok()?;
        Some(v)
    }
}

/// The OpusHead for an Opus input type: its user data when that is one vmmate decodes (a
/// WAVEFORMATEX-derived type carries the bytes after the structure: WebM's CodecPrivate), else
/// one made from the channel count (no pre-skip, no gain). Refused for surround streams and a
/// user data that is an OpusHead of another layout.
fn opus_head(t: &IMFMediaType, channels: Option<u32>) -> Result<Vec<u8>, HRESULT> {
    if let Some(ud) = blob(t, &MF_MT_USER_DATA).filter(|u| u.starts_with(b"OpusHead")) {
        let h = opus::Head::parse(&ud).ok_or(MF_E_INVALIDMEDIATYPE)?;
        if channels.is_some_and(|c| c != h.channels as u32) {
            return Err(MF_E_INVALIDMEDIATYPE);
        }
        // the header alone (trailing bytes dropped: the native side takes at most 1 KB)
        let len = if h.family == 0 {
            19
        } else {
            21 + h.channels as usize
        };
        return Ok(ud[..len].to_vec());
    }
    let c = channels.unwrap_or(2);
    if !(1..=opus::MAX_CHANNELS as u32).contains(&c) {
        return Err(MF_E_INVALIDMEDIATYPE);
    }
    let mut h = b"OpusHead".to_vec();
    h.extend_from_slice(&[1, c as u8, 0, 0, 0x80, 0xbb, 0, 0, 0, 0, 0]);
    Ok(h)
}

/// Validates an Opus input type: MFAudioFormat_Opus at 48 kHz (or no rate), one or two channels.
fn check_opus_input(t: &IMFMediaType) -> Result<Input, HRESULT> {
    if types::guid(t, &MF_MT_SUBTYPE) != Some(MF_AUDIO_FORMAT_OPUS) {
        return Err(MF_E_INVALIDMEDIATYPE);
    }
    if types::u32_of(t, &MF_MT_AUDIO_SAMPLES_PER_SECOND).is_some_and(|r| r != opus::RATE) {
        return Err(MF_E_INVALIDMEDIATYPE);
    }
    let channels = types::u32_of(t, &MF_MT_AUDIO_NUM_CHANNELS).filter(|&c| c != 0);
    let head = opus_head(t, channels)?;
    Ok(Input {
        ty: t.clone(),
        config: None,
        rate: opus::RATE,
        channels: head[9] as u32,
        adts: false,
        opus: Some(head),
        vorbis: None,
    })
}

/// Validates a Vorbis input type: its user data holds the three headers this decoder takes;
/// rate and channels, when the type has them, are the identification header's. The outputs
/// offer the stream's channels up to stereo (surround is downmixed by the decoder).
fn check_vorbis_input(t: &IMFMediaType) -> Result<Input, HRESULT> {
    if !types::guid(t, &MF_MT_SUBTYPE).is_some_and(|s| VORBIS_INPUTS.contains(&s)) {
        return Err(MF_E_INVALIDMEDIATYPE);
    }
    let ud = blob(t, &MF_MT_USER_DATA)
        .filter(|u| u.len() <= crate::mkv::MAX_VORBIS_PRIVATE)
        .ok_or(MF_E_INVALIDMEDIATYPE)?;
    let (channels, rate) = crate::vorbis::stream_layout(&ud).ok_or(MF_E_INVALIDMEDIATYPE)?;
    if types::u32_of(t, &MF_MT_AUDIO_SAMPLES_PER_SECOND).is_some_and(|r| r != 0 && r != rate)
        || types::u32_of(t, &MF_MT_AUDIO_NUM_CHANNELS).is_some_and(|c| c != 0 && c != channels)
    {
        return Err(MF_E_INVALIDMEDIATYPE);
    }
    Ok(Input {
        ty: t.clone(),
        config: None,
        rate,
        channels: channels.min(2),
        adts: false,
        opus: None,
        vorbis: Some(ud.into()),
    })
}

/// Validates an input type (Windows' rules as Wine's tests record them).
fn check_input(kind: Kind, t: &IMFMediaType) -> Result<Input, HRESULT> {
    if types::guid(t, &MF_MT_MAJOR_TYPE) != Some(MFMediaType_Audio) {
        return Err(MF_E_INVALIDMEDIATYPE);
    }
    if kind == Kind::Opus {
        return check_opus_input(t);
    }
    if kind == Kind::Vorbis {
        return check_vorbis_input(t);
    }
    let subtype = types::guid(t, &MF_MT_SUBTYPE)
        .filter(|s| INPUTS.contains(s))
        .ok_or(MF_E_INVALIDMEDIATYPE)?;
    let rate = types::u32_of(t, &MF_MT_AUDIO_SAMPLES_PER_SECOND)
        .filter(|&r| r != 0)
        .ok_or(MF_E_INVALIDMEDIATYPE)?;
    let channels = match types::u32_of(t, &MF_MT_AUDIO_NUM_CHANNELS) {
        Some(c) if c > MAX_CHANNELS => return Err(MF_E_INVALIDMEDIATYPE),
        Some(c) if c != 0 => c,
        _ => 2,
    };
    let (config, adts) = if subtype == MFAudioFormat_ADTS {
        (None, true)
    } else {
        let payload = if subtype == MFAudioFormat_AAC {
            types::u32_of(t, &MF_MT_AAC_PAYLOAD_TYPE).unwrap_or(0)
        } else {
            0
        };
        if payload > 1 {
            return Err(MF_E_INVALIDMEDIATYPE); // ADIF (2) and LOAS (3) are not decoded
        }
        let ud = blob(t, &MF_MT_USER_DATA).ok_or(MF_E_INVALIDMEDIATYPE)?;
        let config = aac::user_data_config(&ud, subtype == MFAudioFormat_AAC)
            .ok_or(MF_E_INVALIDMEDIATYPE)?;
        if config.sample_rate != rate {
            return Err(MF_E_INVALIDMEDIATYPE);
        }
        (Some(config), payload == 1)
    };
    Ok(Input {
        ty: t.clone(),
        config,
        rate,
        channels,
        adts,
        opus: None,
        vorbis: None,
    })
}

/// The output types for an input: its channels (float, PCM), then for more than two channels a
/// stereo downmix (float, PCM).
fn output_type(input: &Input, index: u32) -> Option<windows_core::Result<IMFMediaType>> {
    let many = input.channels > 2;
    if index >= if many { 4 } else { 2 } {
        return None;
    }
    let channels = if index < 2 { input.channels } else { 2 };
    let (subtype, bytes) = if index.is_multiple_of(2) {
        (MFAudioFormat_Float, 4)
    } else {
        (MFAudioFormat_PCM, 2)
    };
    Some(audio_type(&subtype, |t| {
        // SAFETY: COM calls on the new type.
        unsafe {
            t.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, bytes * 8)?;
            t.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, channels)?;
            t.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, input.rate)?;
            t.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, bytes * channels)?;
            t.SetUINT32(
                &MF_MT_AUDIO_AVG_BYTES_PER_SECOND,
                bytes * channels * input.rate,
            )?;
            t.SetUINT32(&MF_MT_ALL_SAMPLES_INDEPENDENT, 1)?;
            if !(many && index < 2) {
                t.SetUINT32(&MF_MT_AUDIO_PREFER_WAVEFORMATEX, 1)?;
            }
            if let Some(mask) = aac::channel_mask(channels) {
                t.SetUINT32(&MF_MT_AUDIO_CHANNEL_MASK, mask)?;
            }
            Ok(())
        }
    }))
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
    let Some(input) = &s.input else {
        return MF_E_TRANSFORM_TYPE_NOT_SET;
    };
    match output_type(input, index) {
        None => MF_E_NO_MORE_TYPES,
        // SAFETY: out checked.
        Some(Ok(t)) => unsafe {
            *out = t.into_raw();
            S_OK
        },
        Some(Err(e)) => e.code(),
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
            s.output = None;
            s.dec = None;
            s.held = None;
        }
        return S_OK;
    };
    let input = match check_input(unsafe { obj(this) }.kind, t) {
        Ok(i) => i,
        Err(hr) => return hr,
    };
    if test {
        return S_OK;
    }
    match types::copy(t) {
        Ok(copy) => s.input = Some(Input { ty: copy, ..input }),
        Err(e) => return e.code(),
    }
    s.output = None;
    s.dec = None;
    s.held = None;
    s.next_time = 0;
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
    let Some(input) = &s.input else {
        return MF_E_TRANSFORM_TYPE_NOT_SET;
    };
    // SAFETY: a borrowed interface pointer from the caller.
    let Some(t) = (unsafe { IMFMediaType::from_raw_borrowed(&ty) }) else {
        if flags & MFT_SET_TYPE_TEST_ONLY.0 as u32 == 0 {
            s.output = None;
        }
        return S_OK;
    };
    if types::guid(t, &MF_MT_MAJOR_TYPE) != Some(MFMediaType_Audio) {
        return MF_E_INVALIDMEDIATYPE;
    }
    let bits = match types::guid(t, &MF_MT_SUBTYPE) {
        Some(g) if g == MFAudioFormat_Float => 32,
        Some(g) if g == MFAudioFormat_PCM => 16,
        _ => return MF_E_INVALIDMEDIATYPE,
    };
    let channels = types::u32_of(t, &MF_MT_AUDIO_NUM_CHANNELS);
    if types::u32_of(t, &MF_MT_AUDIO_BITS_PER_SAMPLE) != Some(bits)
        || types::u32_of(t, &MF_MT_AUDIO_SAMPLES_PER_SECOND) != Some(input.rate)
        || !channels.is_some_and(|c| c == input.channels || c == 2)
    {
        return MF_E_INVALIDMEDIATYPE;
    }
    if flags & MFT_SET_TYPE_TEST_ONLY.0 as u32 == 0 {
        s.output = Some(t.clone());
    }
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
        Some(i) => match types::copy(&i.ty) {
            // SAFETY: out checked.
            Ok(t) => unsafe {
                *out = t.into_raw();
                S_OK
            },
            Err(e) => e.code(),
        },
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
        Some(t) => match types::copy(t) {
            // SAFETY: out checked.
            Ok(t) => unsafe {
                *out = t.into_raw();
                S_OK
            },
            Err(e) => e.code(),
        },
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

unsafe extern "system" fn process_message(this: Ptr, msg: MFT_MESSAGE_TYPE, _: usize) -> HRESULT {
    let mut s = unsafe { obj(this) }.state.lock().unwrap();
    if msg == MFT_MESSAGE_COMMAND_FLUSH {
        s.held = None;
        if let Some((d, _)) = s.dec.as_mut() {
            d.flush();
        }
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

fn sample_bytes(sample: &IMFSample) -> windows_core::Result<Vec<u8>> {
    // SAFETY: COM calls; the buffer stays locked while copied.
    unsafe {
        let b = sample.ConvertToContiguousBuffer()?;
        let (mut p, mut n) = (std::ptr::null_mut(), 0u32);
        b.Lock(&mut p, None, Some(&mut n))?;
        let v = if p.is_null() {
            vec![]
        } else {
            std::slice::from_raw_parts(p, n as usize).to_vec()
        };
        let _ = b.Unlock();
        Ok(v)
    }
}

/// The raw access units in an input sample (ADTS frames unwrapped) and the config they need.
fn access_units(input: &Input, data: &[u8]) -> Option<(AudioConfig, Vec<(usize, usize)>)> {
    if input.opus.is_some() || input.vorbis.is_some() {
        return None;
    }
    if !input.adts {
        return Some((input.config.clone()?, vec![(0, data.len())]));
    }
    let mut units = vec![];
    let mut config = None;
    let mut pos = 0;
    while pos < data.len() {
        let h = aac::adts_header(&data[pos..])?;
        if pos + h.frame_len > data.len() {
            break;
        }
        config.get_or_insert(h.config);
        units.push((pos + h.header_len, h.frame_len - h.header_len));
        pos += h.frame_len;
    }
    Some((config?, units))
}

unsafe fn decode_held(s: &mut State, out: &IMFSample) -> HRESULT {
    let (Some(input), Some(output), Some(held)) =
        (s.input.clone(), s.output.clone(), s.held.clone())
    else {
        return MF_E_TRANSFORM_NEED_MORE_INPUT;
    };
    let Ok(data) = sample_bytes(&held) else {
        s.held = None;
        return E_FAIL;
    };
    let channels = types::u32_of(&output, &MF_MT_AUDIO_NUM_CHANNELS).unwrap_or(2);
    let float = types::guid(&output, &MF_MT_SUBTYPE) == Some(MFAudioFormat_Float);
    // (the units to decode, the decoder's key, the frames per unit at most)
    let (units, key, per_unit) = if let Some(head) = &input.opus {
        // one Opus packet per sample; a malformed one is dropped before the decoder sees it
        let Some(frames) = opus::packet_samples(&data) else {
            s.held = None;
            return MF_E_TRANSFORM_NEED_MORE_INPUT;
        };
        let key = (channels, float as u32, head.clone());
        (vec![(0, data.len())], key, frames as usize)
    } else if input.vorbis.is_some() {
        // one packet per sample; the decoder bounds its own output (half a long block)
        if data.is_empty() {
            s.held = None;
            return MF_E_TRANSFORM_NEED_MORE_INPUT;
        }
        // the headers are the input type's (a new type drops the decoder): not in the key
        let key = (channels, float as u32, vec![]);
        (
            vec![(0, data.len())],
            key,
            crate::vorbis::MAX_PACKET_FRAMES as usize,
        )
    } else {
        let Some((config, units)) = access_units(&input, &data) else {
            s.held = None; // not decodable: dropped
            return MF_E_TRANSFORM_NEED_MORE_INPUT;
        };
        // 1024 frames per access unit, 2048 with SBR (HE-AAC)
        let per_unit = if matches!(config.object_type, 5 | 29) {
            2048
        } else {
            1024
        };
        (
            units,
            (channels, float as u32, config.raw.clone()),
            per_unit,
        )
    };
    if s.dec.as_ref().is_none_or(|(_, k)| *k != key) {
        let d = if input.opus.is_some() {
            NativeAac::opus(&key.2, channels, float)
        } else if let Some(headers) = &input.vorbis {
            NativeAac::vorbis(headers, channels, float)
        } else {
            NativeAac::new(&key.2, channels, float)
        };
        match d {
            Some(d) => s.dec = Some((d, key)),
            None => return E_FAIL,
        }
    }
    let Some((dec, _)) = s.dec.as_mut() else {
        return E_FAIL;
    };
    let frame_bytes = (channels * if float { 4 } else { 2 }) as usize;
    // SAFETY: COM calls on the caller's sample; its buffer stays locked while written.
    unsafe {
        let buffer = match out.GetBufferCount() {
            Ok(1) => out.GetBufferByIndex(0),
            _ => out.ConvertToContiguousBuffer(),
        };
        let Ok(buffer) = buffer else { return E_FAIL };
        let (mut p, mut max) = (std::ptr::null_mut(), 0u32);
        if let Err(e) = buffer.Lock(&mut p, Some(&mut max), None) {
            return e.code();
        }
        // Too small for the units' frames: the input stays held.
        if (max as usize) < units.len() * per_unit * frame_bytes || p.is_null() {
            let _ = buffer.Unlock();
            return MF_E_BUFFERTOOSMALL;
        }
        let dst = std::slice::from_raw_parts_mut(p, max as usize);
        let mut written = 0usize;
        for (off, len) in units {
            // An access unit that does not decode is skipped; what decoded is kept.
            if let Some(n) = dec.decode(&data[off..off + len], &mut dst[written..]) {
                written += n;
            }
        }
        let held_time = held.GetSampleTime().ok();
        // priming (Opus codec delay, shifted to negative times by the demultiplexer): the
        // frames before time 0 are dropped, the rest moved to the front of the buffer
        let mut time = held_time.unwrap_or(s.next_time);
        if (input.opus.is_some() || input.vorbis.is_some()) && held_time.is_some() {
            let (skip, at) =
                crate::splitter::trim_front(time, written / frame_bytes, input.rate, 0);
            if skip > 0 {
                let cut = skip * frame_bytes;
                dst.copy_within(cut..written, 0);
                written -= cut;
                time = at;
            }
        }
        let _ = buffer.Unlock();
        s.held = None;
        if written == 0 {
            return MF_E_TRANSFORM_NEED_MORE_INPUT;
        }
        let _ = buffer.SetCurrentLength(written as u32);
        let frames = (written / frame_bytes) as u64;
        let rate = input.rate.max(1) as u64;
        let duration = ((frames * 10_000_000 + rate / 2) / rate) as i64;
        let _ = out.SetSampleTime(time);
        let _ = out.SetSampleDuration(duration);
        let _ = out.SetUINT32(&MFSampleExtension_CleanPoint, 1);
        s.next_time = time.saturating_add(duration);
    }
    S_OK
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
    if s.held.is_none() {
        buf.dwStatus = MFT_OUTPUT_DATA_BUFFER_NO_SAMPLE.0 as u32;
        return MF_E_TRANSFORM_NEED_MORE_INPUT;
    }
    let Some(sample) = (*buf.pSample).as_ref() else {
        return E_INVALIDARG;
    };
    let hr = unsafe { decode_held(&mut s, sample) };
    if hr == MF_E_TRANSFORM_NEED_MORE_INPUT {
        buf.dwStatus = MFT_OUTPUT_DATA_BUFFER_NO_SAMPLE.0 as u32;
    }
    hr
}

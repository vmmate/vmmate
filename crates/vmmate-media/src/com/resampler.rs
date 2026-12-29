//! `CLSID_CResamplerMediaObject`: the audio resampler ("Resampler MFT" / "Resampler DMO"): PCM
//! and float format conversion, channel mixing and sample-rate conversion (`crate::resample`).
//! One aggregatable object with a Media Foundation transform face (IMFTransform), a DirectX Media
//! Object face (IMediaObject: DirectShow's DMO wrapper, sapi) and property faces (IPropertyBag,
//! IPropertyStore), all driving one stream.
//!
//! Behaviour from Microsoft's documentation of the Audio Resampler DSP; Wine's mf tests
//! (test_audio_convert, the topology loader's resampler case) are the oracle for the details it
//! leaves open: the type lists, which attributes a type must carry, the normalised current
//! types, stream info sizes, and output timestamps (each sample's duration rounded, times the
//! running sum of those durations from the first input's time).
//!
//! Streaming: an input sample is taken whole while no output is waiting (MF_E_NOTACCEPTING /
//! DMO_E_NOTACCEPTING otherwise); output fills the caller's buffer with whole frames and flags
//! more to come. The filter looks ahead (`Resampler::latency_frames`), so the last frames come
//! out after a drain (MFT_MESSAGE_COMMAND_DRAIN, IMediaObject::Discontinuity).

use crate::resample::{Resampler, SampleFormat, Shape};
use std::ffi::c_void;
use std::mem::offset_of;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, MutexGuard};
use windows::Win32::Foundation::{
    E_FAIL, E_INVALIDARG, E_NOINTERFACE, E_NOTIMPL, E_POINTER, S_FALSE, S_OK,
};
use windows::Win32::Media::DxMediaObjects::*;
use windows::Win32::Media::MediaFoundation::*;
use windows_core::{GUID, HRESULT, IUnknown, IUnknown_Vtbl, Interface};

/// CLSID_CResamplerMediaObject (wmcodecdsp.h).
pub const CLSID_RESAMPLER: GUID = GUID::from_u128(0xf447b69e_1884_4a7e_8055_346f74d6edb3);

const IID_IPROPERTY_BAG: GUID = GUID::from_u128(0x55272a00_42cb_11ce_8135_00aa004bb851);
const IID_IPROPERTY_STORE: GUID = GUID::from_u128(0x886d8eeb_8cf2_4446_8d02_cdba1dbdcf99);
/// FORMAT_WaveFormatEx, KSDATAFORMAT_SUBTYPE_PCM / _IEEE_FLOAT (= MEDIASUBTYPE_*).
const FORMAT_WAVE_FORMAT_EX: GUID = GUID::from_u128(0x05589f81_c356_11ce_bf01_00aa0055595a);
const WAVE_FORMAT_PCM: u16 = 1;
const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;
const WAVE_FORMAT_EXTENSIBLE: u16 = 0xfffe;

/// Largest input sample or buffer taken (bytes).
const MAX_INPUT: usize = 16 << 20;
/// 100 ns units per second.
const HNS: i64 = 10_000_000;

// ---- formats ----

/// A type as the caller set it, for the face that set it to read back.
#[derive(Clone)]
enum Set {
    Mf,
    Dmo(DmoType),
}

fn sub_of(float: bool) -> GUID {
    if float {
        MFAudioFormat_Float
    } else {
        MFAudioFormat_PCM
    }
}

fn u32_of(t: &IMFMediaType, key: &GUID) -> Option<u32> {
    // SAFETY: COM call on a live interface.
    unsafe { t.GetUINT32(key) }.ok()
}

/// The shape of an MF type: an audio PCM or float type with every format attribute present
/// (channels, bits, rate, block alignment, bytes per second) and a block alignment that matches
/// the channels and sample size.
fn shape_from_mf(t: &IMFMediaType) -> Result<Shape, HRESULT> {
    let bad = MF_E_INVALIDMEDIATYPE;
    // SAFETY: COM calls on a live interface.
    let (major, sub) = unsafe { (t.GetGUID(&MF_MT_MAJOR_TYPE), t.GetGUID(&MF_MT_SUBTYPE)) };
    if major.ok() != Some(MFMediaType_Audio) {
        return Err(bad);
    }
    let float = match sub {
        Ok(g) if g == MFAudioFormat_Float => true,
        Ok(g) if g == MFAudioFormat_PCM => false,
        _ => return Err(bad),
    };
    let channels = u32_of(t, &MF_MT_AUDIO_NUM_CHANNELS).ok_or(bad)?;
    let bits = u32_of(t, &MF_MT_AUDIO_BITS_PER_SAMPLE).ok_or(bad)?;
    let rate = u32_of(t, &MF_MT_AUDIO_SAMPLES_PER_SECOND).ok_or(bad)?;
    let block = u32_of(t, &MF_MT_AUDIO_BLOCK_ALIGNMENT).ok_or(bad)?;
    u32_of(t, &MF_MT_AUDIO_AVG_BYTES_PER_SECOND).ok_or(bad)?;
    let format = SampleFormat::from_bits(float, bits).ok_or(bad)?;
    let s = Shape {
        format,
        channels,
        rate,
        mask: u32_of(t, &MF_MT_AUDIO_CHANNEL_MASK).unwrap_or(0),
    };
    if !s.valid() || s.block() as u32 != block {
        return Err(bad);
    }
    Ok(s)
}

fn set_shape(t: &IMFMediaType, s: &Shape) -> windows_core::Result<()> {
    let block = s.block() as u32;
    // SAFETY: COM calls on a live type.
    unsafe {
        t.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, s.format.bytes() as u32 * 8)?;
        t.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, s.channels)?;
        t.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, s.rate)?;
        t.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, block)?;
        t.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, block * s.rate)?;
        t.SetUINT32(&MF_MT_ALL_SAMPLES_INDEPENDENT, 1)
    }
}

fn new_type(float: bool) -> windows_core::Result<IMFMediaType> {
    // SAFETY: COM calls on a new type.
    unsafe {
        let t = MFCreateMediaType()?;
        t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
        t.SetGUID(&MF_MT_SUBTYPE, &sub_of(float))?;
        Ok(t)
    }
}

/// Input types offered: float, then PCM, with no format details.
fn mf_input_available(index: u32) -> Option<windows_core::Result<IMFMediaType>> {
    let float = match index {
        0 => true,
        1 => false,
        _ => return None,
    };
    Some(new_type(float).and_then(|t| {
        // SAFETY: COM call on the new type.
        unsafe { t.SetUINT32(&MF_MT_ALL_SAMPLES_INDEPENDENT, 1)? };
        Ok(t)
    }))
}

/// Output types offered (whatever the input): float and PCM without details, then 48 kHz
/// stereo float and 16-bit PCM.
fn mf_output_available(index: u32) -> Option<windows_core::Result<IMFMediaType>> {
    let (float, full) = match index {
        0 => (true, false),
        1 => (false, false),
        2 => (true, true),
        3 => (false, true),
        _ => return None,
    };
    Some(new_type(float).and_then(|t| {
        if full {
            let s = Shape {
                format: if float {
                    SampleFormat::F32
                } else {
                    SampleFormat::I16
                },
                channels: 2,
                rate: 48000,
                mask: 0,
            };
            set_shape(&t, &s)?;
            // SAFETY: COM call on the new type.
            unsafe { t.SetUINT32(&MF_MT_AUDIO_PREFER_WAVEFORMATEX, 1)? };
        } else {
            // SAFETY: COM call on the new type.
            unsafe { t.SetUINT32(&MF_MT_ALL_SAMPLES_INDEPENDENT, 1)? };
        }
        Ok(t)
    }))
}

/// The current input type as the resampler normalises it: the format, independent samples and
/// the channel mask.
fn mf_input_current(s: &Shape) -> windows_core::Result<IMFMediaType> {
    let t = new_type(s.format.is_float())?;
    set_shape(&t, s)?;
    // SAFETY: COM call on the new type.
    unsafe { t.SetUINT32(&MF_MT_AUDIO_CHANNEL_MASK, s.speakers())? };
    Ok(t)
}

/// The current output type: the format, independent samples and the WAVEFORMATEX preference.
fn mf_output_current(s: &Shape) -> windows_core::Result<IMFMediaType> {
    let t = new_type(s.format.is_float())?;
    set_shape(&t, s)?;
    // SAFETY: COM call on the new type.
    unsafe { t.SetUINT32(&MF_MT_AUDIO_PREFER_WAVEFORMATEX, 1)? };
    Ok(t)
}

/// An owned copy of a DMO_MEDIA_TYPE (format block copied, pUnk dropped).
#[derive(Debug, Clone, PartialEq)]
struct DmoType {
    major: GUID,
    subtype: GUID,
    fixed: bool,
    sample_size: u32,
    formattype: GUID,
    format: Vec<u8>,
}

/// Larger format blocks are refused (a WAVEFORMATEXTENSIBLE is 40 bytes).
const MAX_FORMAT: u32 = 4096;

impl DmoType {
    /// # Safety
    /// `p` points to a DMO_MEDIA_TYPE whose pbFormat (when not null) holds cbFormat bytes.
    unsafe fn read(p: *const DMO_MEDIA_TYPE) -> Option<DmoType> {
        // SAFETY: the caller's structure, read field by field (pUnk is not touched).
        unsafe {
            let m = &*p;
            if m.cbFormat > MAX_FORMAT {
                return None;
            }
            let format = if m.pbFormat.is_null() || m.cbFormat == 0 {
                vec![]
            } else {
                std::slice::from_raw_parts(m.pbFormat, m.cbFormat as usize).to_vec()
            };
            Some(DmoType {
                major: m.majortype,
                subtype: m.subtype,
                fixed: m.bFixedSizeSamples.as_bool(),
                sample_size: m.lSampleSize,
                formattype: m.formattype,
                format,
            })
        }
    }

    /// Fills the caller's DMO_MEDIA_TYPE (format block from CoTaskMemAlloc, as MoFreeMediaType
    /// expects).
    ///
    /// # Safety
    /// `out` is writable.
    unsafe fn write(&self, out: *mut DMO_MEDIA_TYPE) -> HRESULT {
        let mut pb = std::ptr::null_mut::<u8>();
        if !self.format.is_empty() {
            // SAFETY: a fresh allocation of the block's size, filled below.
            unsafe {
                pb = windows::Win32::System::Com::CoTaskMemAlloc(self.format.len()) as *mut u8;
                if pb.is_null() {
                    return windows::Win32::Foundation::E_OUTOFMEMORY;
                }
                std::ptr::copy_nonoverlapping(self.format.as_ptr(), pb, self.format.len());
            }
        }
        let m = DMO_MEDIA_TYPE {
            majortype: self.major,
            subtype: self.subtype,
            bFixedSizeSamples: self.fixed.into(),
            bTemporalCompression: false.into(),
            lSampleSize: self.sample_size,
            formattype: self.formattype,
            pUnk: std::mem::ManuallyDrop::new(None),
            cbFormat: self.format.len() as u32,
            pbFormat: pb,
        };
        // SAFETY: out is writable; what it held is the caller's to have freed.
        unsafe { std::ptr::write(out, m) };
        S_OK
    }

    fn bare(float: bool) -> DmoType {
        DmoType {
            major: MEDIATYPE_Audio,
            subtype: if float {
                MEDIASUBTYPE_IEEE_FLOAT
            } else {
                MEDIASUBTYPE_PCM
            },
            fixed: true,
            sample_size: 0,
            formattype: GUID::zeroed(),
            format: vec![],
        }
    }

    fn of_shape(s: &Shape) -> DmoType {
        let mut t = DmoType::bare(s.format.is_float());
        t.sample_size = s.block() as u32;
        t.formattype = FORMAT_WAVE_FORMAT_EX;
        t.format = wave_format(s);
        t
    }
}

/// A WAVEFORMATEX (or WAVEFORMATEXTENSIBLE for more than two channels or 24-bit samples).
fn wave_format(s: &Shape) -> Vec<u8> {
    let block = s.block() as u32;
    let bits = s.format.bytes() as u16 * 8;
    let ext = s.channels > 2 || s.format == SampleFormat::I24;
    let tag = if ext {
        WAVE_FORMAT_EXTENSIBLE
    } else if s.format.is_float() {
        WAVE_FORMAT_IEEE_FLOAT
    } else {
        WAVE_FORMAT_PCM
    };
    let mut v = Vec::with_capacity(40);
    v.extend_from_slice(&tag.to_le_bytes());
    v.extend_from_slice(&(s.channels as u16).to_le_bytes());
    v.extend_from_slice(&s.rate.to_le_bytes());
    v.extend_from_slice(&(block * s.rate).to_le_bytes());
    v.extend_from_slice(&(block as u16).to_le_bytes());
    v.extend_from_slice(&bits.to_le_bytes());
    if ext {
        v.extend_from_slice(&22u16.to_le_bytes());
        v.extend_from_slice(&bits.to_le_bytes()); // wValidBitsPerSample
        v.extend_from_slice(&s.speakers().to_le_bytes());
        let sub = if s.format.is_float() {
            MEDIASUBTYPE_IEEE_FLOAT
        } else {
            MEDIASUBTYPE_PCM
        };
        v.extend_from_slice(&guid_bytes(&sub));
    } else {
        v.extend_from_slice(&0u16.to_le_bytes());
    }
    v
}

/// A GUID in its in-memory (little-endian fields) layout.
fn guid_bytes(g: &GUID) -> [u8; 16] {
    let mut b = [0u8; 16];
    b[..4].copy_from_slice(&g.data1.to_le_bytes());
    b[4..6].copy_from_slice(&g.data2.to_le_bytes());
    b[6..8].copy_from_slice(&g.data3.to_le_bytes());
    b[8..].copy_from_slice(&g.data4);
    b
}

/// The shape of a WAVEFORMATEX / WAVEFORMATEXTENSIBLE block (PCM or float only), checked for
/// consistency (block alignment matches channels and sample size).
fn shape_from_wave_format(b: &[u8]) -> Option<Shape> {
    if b.len() < 16 {
        return None;
    }
    let u16_at = |o: usize| u16::from_le_bytes([b[o], b[o + 1]]);
    let u32_at = |o: usize| u32::from_le_bytes(b[o..o + 4].try_into().unwrap());
    let tag = u16_at(0);
    let channels = u16_at(2) as u32;
    let rate = u32_at(4);
    let block = u16_at(12) as u32;
    let bits = u16_at(14) as u32;
    let (float, mask) = match tag {
        WAVE_FORMAT_PCM => (false, 0),
        WAVE_FORMAT_IEEE_FLOAT => (true, 0),
        WAVE_FORMAT_EXTENSIBLE if b.len() >= 40 => {
            let sub = &b[24..40];
            let float = if sub == guid_bytes(&MEDIASUBTYPE_IEEE_FLOAT) {
                true
            } else if sub == guid_bytes(&MEDIASUBTYPE_PCM) {
                false
            } else {
                return None;
            };
            (float, u32_at(20))
        }
        _ => return None,
    };
    let s = Shape {
        format: SampleFormat::from_bits(float, bits)?,
        channels,
        rate,
        mask,
    };
    (s.valid() && s.block() as u32 == block).then_some(s)
}

fn shape_from_dmo(d: &DmoType) -> Option<Shape> {
    if d.major != MEDIATYPE_Audio || d.formattype != FORMAT_WAVE_FORMAT_EX {
        return None;
    }
    let s = shape_from_wave_format(&d.format)?;
    let want = if s.format.is_float() {
        MEDIASUBTYPE_IEEE_FLOAT
    } else {
        MEDIASUBTYPE_PCM
    };
    (d.subtype == want).then_some(s)
}

// ---- stream state ----

struct State {
    input: Option<(Shape, Set)>,
    output: Option<(Shape, Set)>,
    rs: Option<Resampler>,
    /// Time of the next output frame (100 ns), from the first input's time.
    next_time: Option<i64>,
}

impl State {
    fn new() -> State {
        State {
            input: None,
            output: None,
            rs: None,
            next_time: None,
        }
    }

    fn ready(&self) -> bool {
        self.rs.is_some()
    }

    /// (Re)builds the converter after a type change.
    fn rebuild(&mut self) {
        self.rs = match (&self.input, &self.output) {
            (Some((i, _)), Some((o, _))) => Resampler::new(*i, *o),
            _ => None,
        };
        self.next_time = None;
    }

    fn set_input(&mut self, t: Option<(Shape, Set)>) {
        if t.is_none() {
            self.output = None;
        }
        self.input = t;
        self.rebuild();
    }

    fn set_output(&mut self, t: Option<(Shape, Set)>) {
        self.output = t;
        self.rebuild();
    }

    fn flush(&mut self) {
        if let Some(r) = self.rs.as_mut() {
            r.reset();
        }
        self.next_time = None;
    }

    /// Input is taken while no output waits and no drain is in progress.
    fn accepts(&self) -> bool {
        self.rs
            .as_ref()
            .is_some_and(|r| !r.draining() && r.available() == 0)
    }

    fn has_output(&self) -> bool {
        self.rs.as_ref().is_some_and(|r| r.available() > 0)
    }

    fn push(&mut self, data: &[u8], time: Option<i64>) -> Result<(), HRESULT> {
        let r = self.rs.as_mut().ok_or(MF_E_TRANSFORM_TYPE_NOT_SET)?;
        if !r.push(data) {
            // more than the buffer ever holds: refused for good, not "later"
            return Err(if r.buffered() == 0 {
                E_INVALIDARG
            } else {
                MF_E_NOTACCEPTING
            });
        }
        if self.next_time.is_none() {
            self.next_time = Some(time.unwrap_or(0));
        }
        Ok(())
    }

    /// Writes whole output frames into `dst`; (bytes, time, duration), None when there is
    /// nothing to write. A drained stream that has given everything starts over.
    fn pull(&mut self, dst: &mut [u8]) -> Result<Option<(usize, i64, i64)>, HRESULT> {
        let r = self.rs.as_mut().ok_or(MF_E_TRANSFORM_TYPE_NOT_SET)?;
        if r.available() == 0 {
            if r.draining() {
                r.end_drain();
                self.next_time = None;
            }
            return Ok(None);
        }
        let block = r.output().block();
        if dst.len() < block {
            return Err(MF_E_BUFFERTOOSMALL);
        }
        let rate = r.output().rate as i64;
        let n = r.pull(dst);
        let duration = (n as i64 * HNS + rate / 2) / rate;
        let time = self.next_time.unwrap_or(0);
        self.next_time = Some(time.saturating_add(duration));
        Ok(Some((n * block, time, duration)))
    }
}

// ---- the object ----

#[repr(C)]
pub struct Obj {
    unk: &'static IUnknown_Vtbl,
    mft: &'static IMFTransform_Vtbl,
    dmo: &'static IMediaObject_Vtbl,
    bag: &'static BagVtbl,
    store: &'static StoreVtbl,
    refs: AtomicU32,
    /// The controlling IUnknown: the aggregating object's, else `unk` here.
    outer: *mut c_void,
    state: Mutex<State>,
}

impl Obj {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// # Safety
/// `p` points at the `$field` vtable pointer of a live Obj.
macro_rules! from_face {
    ($p:expr, $field:ident) => {
        unsafe { &*(($p as *mut u8).sub(offset_of!(Obj, $field)) as *const Obj) }
    };
}

unsafe fn outer_vtbl(o: &Obj) -> &IUnknown_Vtbl {
    // SAFETY: outer points to a COM object (its first field is its vtable pointer).
    unsafe { &**(o.outer as *const *const IUnknown_Vtbl) }
}

macro_rules! delegating_unknown {
    ($qi:ident, $add:ident, $rel:ident, $field:ident) => {
        unsafe extern "system" fn $qi(
            this: *mut c_void,
            iid: *const GUID,
            out: *mut *mut c_void,
        ) -> HRESULT {
            let o = from_face!(this, $field);
            // SAFETY: the controlling unknown answers for every face.
            unsafe { (outer_vtbl(o).QueryInterface)(o.outer, iid, out) }
        }
        unsafe extern "system" fn $add(this: *mut c_void) -> u32 {
            let o = from_face!(this, $field);
            // SAFETY: as above.
            unsafe { (outer_vtbl(o).AddRef)(o.outer) }
        }
        unsafe extern "system" fn $rel(this: *mut c_void) -> u32 {
            let o = from_face!(this, $field);
            // SAFETY: as above.
            unsafe { (outer_vtbl(o).Release)(o.outer) }
        }
    };
}

delegating_unknown!(mft_qi, mft_add, mft_rel, mft);
delegating_unknown!(dmo_qi, dmo_add, dmo_rel, dmo);
delegating_unknown!(bag_qi, bag_add, bag_rel, bag);
delegating_unknown!(store_qi, store_add, store_rel, store);

unsafe extern "system" fn inner_qi(
    this: *mut c_void,
    iid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    if iid.is_null() || out.is_null() {
        return E_POINTER;
    }
    let o = from_face!(this, unk);
    let base = o as *const Obj as *mut u8;
    // SAFETY: checked pointers; the faces are fields of the live object.
    unsafe {
        let iid = &*iid;
        let face = if *iid == IUnknown::IID {
            inner_add(this);
            *out = this;
            return S_OK;
        } else if *iid == IMFTransform::IID {
            offset_of!(Obj, mft)
        } else if *iid == IMediaObject::IID {
            offset_of!(Obj, dmo)
        } else if *iid == IID_IPROPERTY_BAG {
            offset_of!(Obj, bag)
        } else if *iid == IID_IPROPERTY_STORE {
            offset_of!(Obj, store)
        } else {
            *out = std::ptr::null_mut();
            return E_NOINTERFACE;
        };
        (outer_vtbl(o).AddRef)(o.outer);
        *out = base.add(face) as *mut c_void;
    }
    S_OK
}

unsafe extern "system" fn inner_add(this: *mut c_void) -> u32 {
    from_face!(this, unk).refs.fetch_add(1, Ordering::Relaxed) + 1
}

unsafe extern "system" fn inner_rel(this: *mut c_void) -> u32 {
    let o = from_face!(this, unk);
    let n = o.refs.fetch_sub(1, Ordering::Release) - 1;
    if n == 0 {
        std::sync::atomic::fence(Ordering::Acquire);
        // SAFETY: the last reference; the object was boxed by create.
        drop(unsafe { Box::from_raw(o as *const Obj as *mut Obj) });
    }
    n
}

static UNK_VTBL: IUnknown_Vtbl = IUnknown_Vtbl {
    QueryInterface: inner_qi,
    AddRef: inner_add,
    Release: inner_rel,
};

/// Creates a resampler, aggregated by `outer` when it is not null (then `iid` must be IUnknown
/// and the inner unknown is returned).
///
/// # Safety
/// `out` is writable; `outer`, when not null, is a live IUnknown that outlives the object.
pub unsafe fn create(outer: *mut c_void, iid: &GUID, out: *mut *mut c_void) -> HRESULT {
    if !outer.is_null() && *iid != IUnknown::IID {
        return windows::Win32::Foundation::CLASS_E_NOAGGREGATION;
    }
    let obj = Box::into_raw(Box::new(Obj {
        unk: &UNK_VTBL,
        mft: &MFT_VTBL,
        dmo: &DMO_VTBL,
        bag: &BAG_VTBL,
        store: &STORE_VTBL,
        refs: AtomicU32::new(1),
        outer: std::ptr::null_mut(),
        state: Mutex::new(State::new()),
    }));
    // SAFETY: obj is live with one (inner) reference, which the result replaces.
    unsafe {
        let inner = (obj as *mut u8).add(offset_of!(Obj, unk)) as *mut c_void;
        (*obj).outer = if outer.is_null() { inner } else { outer };
        if !outer.is_null() {
            *out = inner;
            return S_OK;
        }
        let hr = inner_qi(inner, iid, out);
        inner_rel(inner);
        hr
    }
}

// ---- IMFTransform ----

fn mft_out<T: Interface>(out: *mut *mut c_void, r: windows_core::Result<T>) -> HRESULT {
    match r {
        // SAFETY: out was checked by the caller.
        Ok(t) => unsafe {
            *out = t.into_raw();
            S_OK
        },
        Err(e) => e.code(),
    }
}

unsafe extern "system" fn mft_limits(
    _: *mut c_void,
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

unsafe extern "system" fn mft_count(_: *mut c_void, i: *mut u32, o: *mut u32) -> HRESULT {
    if i.is_null() || o.is_null() {
        return E_POINTER;
    }
    // SAFETY: checked pointers.
    unsafe { (*i, *o) = (1, 1) };
    S_OK
}

unsafe extern "system" fn mft_ids(
    _: *mut c_void,
    _: u32,
    _: *mut u32,
    _: u32,
    _: *mut u32,
) -> HRESULT {
    E_NOTIMPL
}

unsafe extern "system" fn mft_in_info(
    this: *mut c_void,
    id: u32,
    info: *mut MFT_INPUT_STREAM_INFO,
) -> HRESULT {
    if id != 0 {
        return MF_E_INVALIDSTREAMNUMBER;
    }
    if info.is_null() {
        return E_POINTER;
    }
    let s = from_face!(this, mft).lock();
    let r = s.rs.as_ref();
    // SAFETY: checked pointer; zeroed when the types are not set, as Windows leaves it.
    unsafe {
        *info = MFT_INPUT_STREAM_INFO {
            hnsMaxLatency: 0,
            dwFlags: 0,
            cbSize: r.map_or(0, |r| r.input().block() as u32),
            cbMaxLookahead: 0,
            cbAlignment: r.map_or(0, |_| 1),
        };
    }
    if r.is_some() {
        S_OK
    } else {
        MF_E_TRANSFORM_TYPE_NOT_SET
    }
}

unsafe extern "system" fn mft_out_info(
    this: *mut c_void,
    id: u32,
    info: *mut MFT_OUTPUT_STREAM_INFO,
) -> HRESULT {
    if id != 0 {
        return MF_E_INVALIDSTREAMNUMBER;
    }
    if info.is_null() {
        return E_POINTER;
    }
    let s = from_face!(this, mft).lock();
    let r = s.rs.as_ref();
    // SAFETY: checked pointer.
    unsafe {
        *info = MFT_OUTPUT_STREAM_INFO {
            dwFlags: 0,
            cbSize: r.map_or(0, |r| r.output().block() as u32),
            cbAlignment: r.map_or(0, |_| 1),
        };
    }
    if r.is_some() {
        S_OK
    } else {
        MF_E_TRANSFORM_TYPE_NOT_SET
    }
}

unsafe extern "system" fn mft_attributes(_: *mut c_void, _: *mut *mut c_void) -> HRESULT {
    E_NOTIMPL
}

unsafe extern "system" fn mft_stream_attributes(
    _: *mut c_void,
    _: u32,
    _: *mut *mut c_void,
) -> HRESULT {
    E_NOTIMPL
}

unsafe extern "system" fn mft_delete_stream(_: *mut c_void, _: u32) -> HRESULT {
    E_NOTIMPL
}

unsafe extern "system" fn mft_add_streams(_: *mut c_void, _: u32, _: *const u32) -> HRESULT {
    E_NOTIMPL
}

unsafe extern "system" fn mft_in_available(
    _: *mut c_void,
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
    match mf_input_available(index) {
        None => MF_E_NO_MORE_TYPES,
        Some(r) => mft_out(out, r),
    }
}

unsafe extern "system" fn mft_out_available(
    _: *mut c_void,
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
    match mf_output_available(index) {
        None => MF_E_NO_MORE_TYPES,
        Some(r) => mft_out(out, r),
    }
}

fn test_only(flags: u32) -> bool {
    flags & MFT_SET_TYPE_TEST_ONLY.0 as u32 != 0
}

unsafe extern "system" fn mft_set_in(
    this: *mut c_void,
    id: u32,
    ty: *mut c_void,
    flags: u32,
) -> HRESULT {
    if id != 0 {
        return MF_E_INVALIDSTREAMNUMBER;
    }
    let o = from_face!(this, mft);
    // SAFETY: a borrowed interface pointer from the caller.
    let Some(t) = (unsafe { IMFMediaType::from_raw_borrowed(&ty) }) else {
        if !test_only(flags) {
            o.lock().set_input(None);
        }
        return S_OK;
    };
    let shape = match shape_from_mf(t) {
        Ok(s) => s,
        Err(hr) => return hr,
    };
    if !test_only(flags) {
        o.lock().set_input(Some((shape, Set::Mf)));
    }
    S_OK
}

unsafe extern "system" fn mft_set_out(
    this: *mut c_void,
    id: u32,
    ty: *mut c_void,
    flags: u32,
) -> HRESULT {
    if id != 0 {
        return MF_E_INVALIDSTREAMNUMBER;
    }
    let o = from_face!(this, mft);
    // SAFETY: a borrowed interface pointer from the caller.
    let t = unsafe { IMFMediaType::from_raw_borrowed(&ty) };
    // the caller's type is read before our lock is taken (no app calls under it)
    let parsed = t.map(shape_from_mf);
    let mut s = o.lock();
    let Some(parsed) = parsed else {
        if !test_only(flags) {
            s.set_output(None);
        }
        return S_OK;
    };
    if s.input.is_none() {
        return MF_E_TRANSFORM_TYPE_NOT_SET;
    }
    let shape = match parsed {
        Ok(s) => s,
        Err(hr) => return hr,
    };
    if !test_only(flags) {
        s.set_output(Some((shape, Set::Mf)));
    }
    S_OK
}

unsafe extern "system" fn mft_in_current(
    this: *mut c_void,
    id: u32,
    out: *mut *mut c_void,
) -> HRESULT {
    if id != 0 {
        return MF_E_INVALIDSTREAMNUMBER;
    }
    if out.is_null() {
        return E_POINTER;
    }
    let s = from_face!(this, mft).lock();
    match &s.input {
        None => MF_E_TRANSFORM_TYPE_NOT_SET,
        Some((shape, _)) => mft_out(out, mf_input_current(shape)),
    }
}

unsafe extern "system" fn mft_out_current(
    this: *mut c_void,
    id: u32,
    out: *mut *mut c_void,
) -> HRESULT {
    if id != 0 {
        return MF_E_INVALIDSTREAMNUMBER;
    }
    if out.is_null() {
        return E_POINTER;
    }
    let s = from_face!(this, mft).lock();
    match &s.output {
        None => MF_E_TRANSFORM_TYPE_NOT_SET,
        Some((shape, _)) => mft_out(out, mf_output_current(shape)),
    }
}

unsafe extern "system" fn mft_in_status(this: *mut c_void, id: u32, flags: *mut u32) -> HRESULT {
    if id != 0 {
        return MF_E_INVALIDSTREAMNUMBER;
    }
    if flags.is_null() {
        return E_POINTER;
    }
    let s = from_face!(this, mft).lock();
    if !s.ready() {
        return MF_E_TRANSFORM_TYPE_NOT_SET;
    }
    // SAFETY: checked pointer.
    unsafe {
        *flags = if s.accepts() {
            MFT_INPUT_STATUS_ACCEPT_DATA.0 as u32
        } else {
            0
        }
    };
    S_OK
}

unsafe extern "system" fn mft_out_status(this: *mut c_void, flags: *mut u32) -> HRESULT {
    if flags.is_null() {
        return E_POINTER;
    }
    let s = from_face!(this, mft).lock();
    if !s.ready() {
        return MF_E_TRANSFORM_TYPE_NOT_SET;
    }
    // SAFETY: checked pointer.
    unsafe {
        *flags = if s.has_output() {
            MFT_OUTPUT_STATUS_SAMPLE_READY.0 as u32
        } else {
            0
        }
    };
    S_OK
}

unsafe extern "system" fn mft_bounds(_: *mut c_void, _: i64, _: i64) -> HRESULT {
    E_NOTIMPL
}

unsafe extern "system" fn mft_event(_: *mut c_void, _: u32, _: *mut c_void) -> HRESULT {
    E_NOTIMPL
}

unsafe extern "system" fn mft_message(
    this: *mut c_void,
    msg: MFT_MESSAGE_TYPE,
    _param: usize,
) -> HRESULT {
    let mut s = from_face!(this, mft).lock();
    match msg {
        MFT_MESSAGE_COMMAND_FLUSH => s.flush(),
        MFT_MESSAGE_COMMAND_DRAIN => {
            if let Some(r) = s.rs.as_mut() {
                r.drain();
            }
        }
        _ => {}
    }
    S_OK
}

unsafe extern "system" fn mft_process_input(
    this: *mut c_void,
    id: u32,
    sample: *mut c_void,
    flags: u32,
) -> HRESULT {
    if id != 0 {
        return MF_E_INVALIDSTREAMNUMBER;
    }
    // SAFETY: a borrowed interface pointer from the caller.
    let Some(sample) = (unsafe { IMFSample::from_raw_borrowed(&sample) }) else {
        return E_POINTER;
    };
    if flags != 0 {
        return E_INVALIDARG;
    }
    let o = from_face!(this, mft);
    {
        let s = o.lock();
        if !s.ready() {
            return MF_E_TRANSFORM_TYPE_NOT_SET;
        }
        if !s.accepts() {
            return MF_E_NOTACCEPTING;
        }
    }
    // The caller's sample is read without our lock held (no app calls under it): its bytes are
    // copied out while its buffer is locked.
    // SAFETY: COM calls on the caller's sample.
    let (time, data) = unsafe {
        let time = sample.GetSampleTime().ok();
        let buffer = match sample.ConvertToContiguousBuffer() {
            Ok(b) => b,
            Err(e) => return e.code(),
        };
        let (mut p, mut len) = (std::ptr::null_mut(), 0u32);
        if let Err(e) = buffer.Lock(&mut p, None, Some(&mut len)) {
            return e.code();
        }
        let data = if p.is_null() || len as usize > MAX_INPUT {
            None
        } else {
            Some(std::slice::from_raw_parts(p, len as usize).to_vec())
        };
        let _ = buffer.Unlock();
        let Some(data) = data else {
            return E_INVALIDARG;
        };
        (time, data)
    };
    let mut s = o.lock();
    if !s.ready() {
        return MF_E_TRANSFORM_TYPE_NOT_SET;
    }
    if !s.accepts() {
        return MF_E_NOTACCEPTING;
    }
    match s.push(&data, time) {
        Ok(()) => S_OK,
        Err(hr) => hr,
    }
}

unsafe extern "system" fn mft_process_output(
    this: *mut c_void,
    flags: u32,
    count: u32,
    data: *mut MFT_OUTPUT_DATA_BUFFER,
    status: *mut u32,
) -> HRESULT {
    if data.is_null() || status.is_null() {
        return E_POINTER;
    }
    if count != 1 || flags != 0 {
        return E_INVALIDARG;
    }
    // SAFETY: the caller's one output description and status word.
    let (d, status) = unsafe { (&mut *data, &mut *status) };
    *status = 0;
    d.dwStatus = 0;
    let o = from_face!(this, mft);
    if !o.lock().ready() {
        return MF_E_TRANSFORM_TYPE_NOT_SET;
    }
    let Some(sample) = (*d.pSample).clone() else {
        return E_INVALIDARG;
    };
    // The caller's buffer is locked and its metadata set without our lock held (no app calls
    // under it); only the conversion into its memory runs under our lock.
    // SAFETY: COM calls on the caller's sample and its buffer, written while locked.
    unsafe {
        let buffer = match sample.ConvertToContiguousBuffer() {
            Ok(b) => b,
            Err(e) => return e.code(),
        };
        let (mut p, mut max) = (std::ptr::null_mut(), 0u32);
        if let Err(e) = buffer.Lock(&mut p, Some(&mut max), None) {
            return e.code();
        }
        let (r, more) = if p.is_null() {
            (Err(E_FAIL), false)
        } else {
            let mut s = o.lock();
            let r = s.pull(std::slice::from_raw_parts_mut(p, max as usize));
            (r, s.has_output())
        };
        let _ = buffer.Unlock();
        match r {
            Err(hr) => return hr,
            Ok(None) => {
                let _ = buffer.SetCurrentLength(0);
                return MF_E_TRANSFORM_NEED_MORE_INPUT;
            }
            Ok(Some((n, time, duration))) => {
                let _ = buffer.SetCurrentLength(n as u32);
                let _ = sample.SetSampleTime(time);
                let _ = sample.SetSampleDuration(duration);
                let _ = sample.SetUINT32(&MFSampleExtension_CleanPoint, 1);
            }
        }
        if more {
            d.dwStatus = MFT_OUTPUT_DATA_BUFFER_INCOMPLETE.0 as u32;
        }
    }
    S_OK
}

static MFT_VTBL: IMFTransform_Vtbl = IMFTransform_Vtbl {
    base__: IUnknown_Vtbl {
        QueryInterface: mft_qi,
        AddRef: mft_add,
        Release: mft_rel,
    },
    GetStreamLimits: mft_limits,
    GetStreamCount: mft_count,
    GetStreamIDs: mft_ids,
    GetInputStreamInfo: mft_in_info,
    GetOutputStreamInfo: mft_out_info,
    GetAttributes: mft_attributes,
    GetInputStreamAttributes: mft_stream_attributes,
    GetOutputStreamAttributes: mft_stream_attributes,
    DeleteInputStream: mft_delete_stream,
    AddInputStreams: mft_add_streams,
    GetInputAvailableType: mft_in_available,
    GetOutputAvailableType: mft_out_available,
    SetInputType: mft_set_in,
    SetOutputType: mft_set_out,
    GetInputCurrentType: mft_in_current,
    GetOutputCurrentType: mft_out_current,
    GetInputStatus: mft_in_status,
    GetOutputStatus: mft_out_status,
    SetOutputBounds: mft_bounds,
    ProcessEvent: mft_event,
    ProcessMessage: mft_message,
    ProcessInput: mft_process_input,
    ProcessOutput: mft_process_output,
};

// ---- IMediaObject ----

const CLEAR: u32 = DMO_SET_TYPEF_CLEAR.0 as u32;
const TEST: u32 = DMO_SET_TYPEF_TEST_ONLY.0 as u32;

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
    unsafe { *flags = 0 };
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
    unsafe { *flags = DMO_OUTPUT_STREAMF_WHOLE_SAMPLES.0 as u32 };
    S_OK
}

unsafe extern "system" fn dmo_available(
    _: *mut c_void,
    idx: u32,
    index: u32,
    mt: *mut DMO_MEDIA_TYPE,
) -> HRESULT {
    if idx != 0 {
        return DMO_E_INVALIDSTREAMINDEX;
    }
    let float = match index {
        0 => true,
        1 => false,
        _ => return DMO_E_NO_MORE_ITEMS,
    };
    if mt.is_null() {
        return S_OK;
    }
    // SAFETY: the caller's structure.
    unsafe { DmoType::bare(float).write(mt) }
}

/// Shared by both SetInputType and SetOutputType.
unsafe fn dmo_set(
    this: *mut c_void,
    idx: u32,
    mt: *const DMO_MEDIA_TYPE,
    flags: u32,
    input: bool,
) -> HRESULT {
    if idx != 0 {
        return DMO_E_INVALIDSTREAMINDEX;
    }
    let o = from_face!(this, dmo);
    let mut s = o.lock();
    if flags & CLEAR != 0 {
        if input {
            s.set_input(None);
        } else {
            s.set_output(None);
        }
        return S_OK;
    }
    if mt.is_null() {
        return E_POINTER;
    }
    if flags & !TEST != 0 {
        return E_INVALIDARG;
    }
    // SAFETY: the caller's structure.
    let Some(d) = (unsafe { DmoType::read(mt) }) else {
        return DMO_E_TYPE_NOT_ACCEPTED;
    };
    let Some(shape) = shape_from_dmo(&d) else {
        return DMO_E_TYPE_NOT_ACCEPTED;
    };
    if flags & TEST == 0 {
        if input {
            s.set_input(Some((shape, Set::Dmo(d))));
        } else {
            s.set_output(Some((shape, Set::Dmo(d))));
        }
    }
    S_OK
}

unsafe extern "system" fn dmo_set_in(
    this: *mut c_void,
    idx: u32,
    mt: *const DMO_MEDIA_TYPE,
    flags: u32,
) -> HRESULT {
    // SAFETY: forwarded caller contract.
    unsafe { dmo_set(this, idx, mt, flags, true) }
}

unsafe extern "system" fn dmo_set_out(
    this: *mut c_void,
    idx: u32,
    mt: *const DMO_MEDIA_TYPE,
    flags: u32,
) -> HRESULT {
    // SAFETY: forwarded caller contract.
    unsafe { dmo_set(this, idx, mt, flags, false) }
}

unsafe fn dmo_current(
    this: *mut c_void,
    idx: u32,
    mt: *mut DMO_MEDIA_TYPE,
    input: bool,
) -> HRESULT {
    if idx != 0 {
        return DMO_E_INVALIDSTREAMINDEX;
    }
    let s = from_face!(this, dmo).lock();
    let set = if input { &s.input } else { &s.output };
    let t = match set {
        None => return DMO_E_TYPE_NOT_SET,
        Some((_, Set::Dmo(d))) => d.clone(),
        Some((shape, Set::Mf)) => DmoType::of_shape(shape),
    };
    if mt.is_null() {
        return E_POINTER;
    }
    // SAFETY: the caller's structure.
    unsafe { t.write(mt) }
}

unsafe extern "system" fn dmo_in_current(
    this: *mut c_void,
    idx: u32,
    mt: *mut DMO_MEDIA_TYPE,
) -> HRESULT {
    // SAFETY: forwarded caller contract.
    unsafe { dmo_current(this, idx, mt, true) }
}

unsafe extern "system" fn dmo_out_current(
    this: *mut c_void,
    idx: u32,
    mt: *mut DMO_MEDIA_TYPE,
) -> HRESULT {
    // SAFETY: forwarded caller contract.
    unsafe { dmo_current(this, idx, mt, false) }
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
    let s = from_face!(this, dmo).lock();
    let Some((i, _)) = &s.input else {
        return DMO_E_TYPE_NOT_SET;
    };
    // SAFETY: checked pointers.
    unsafe { (*size, *lookahead, *align) = (i.block() as u32, 0, 1) };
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
    let s = from_face!(this, dmo).lock();
    let Some((o, _)) = &s.output else {
        return DMO_E_TYPE_NOT_SET;
    };
    // SAFETY: checked pointers.
    unsafe { (*size, *align) = (o.block() as u32, 1) };
    S_OK
}

unsafe extern "system" fn dmo_get_latency(
    this: *mut c_void,
    idx: u32,
    latency: *mut i64,
) -> HRESULT {
    if idx != 0 {
        return DMO_E_INVALIDSTREAMINDEX;
    }
    if latency.is_null() {
        return E_POINTER;
    }
    let s = from_face!(this, dmo).lock();
    let Some(r) = s.rs.as_ref() else {
        return DMO_E_TYPE_NOT_SET;
    };
    // SAFETY: checked pointer.
    unsafe { *latency = r.latency_frames() as i64 * HNS / r.input().rate as i64 };
    S_OK
}

unsafe extern "system" fn dmo_set_latency(_: *mut c_void, _: u32, _: i64) -> HRESULT {
    E_NOTIMPL
}

unsafe extern "system" fn dmo_flush(this: *mut c_void) -> HRESULT {
    from_face!(this, dmo).lock().flush();
    S_OK
}

unsafe extern "system" fn dmo_discontinuity(this: *mut c_void, idx: u32) -> HRESULT {
    if idx != 0 {
        return DMO_E_INVALIDSTREAMINDEX;
    }
    let mut s = from_face!(this, dmo).lock();
    if let Some(r) = s.rs.as_mut() {
        r.drain();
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
    let ok = from_face!(this, dmo).lock().accepts();
    // SAFETY: checked pointer.
    unsafe {
        *flags = if ok {
            DMO_INPUT_STATUSF_ACCEPT_DATA.0 as u32
        } else {
            0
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
    _length: i64,
) -> HRESULT {
    if idx != 0 {
        return DMO_E_INVALIDSTREAMINDEX;
    }
    // SAFETY: a borrowed interface pointer from the caller.
    let Some(buffer) = (unsafe { IMediaBuffer::from_raw_borrowed(&buffer) }) else {
        return E_POINTER;
    };
    let o = from_face!(this, dmo);
    {
        let s = o.lock();
        if !s.ready() {
            return DMO_E_TYPE_NOT_SET;
        }
        if !s.accepts() {
            return DMO_E_NOTACCEPTING;
        }
    }
    let (mut p, mut n) = (std::ptr::null_mut(), 0u32);
    // The caller's buffer is read without our lock held (no app calls under it).
    // SAFETY: COM call with out-pointers to locals; the bytes are copied before returning.
    let data = unsafe {
        if let Err(e) = buffer.GetBufferAndLength(Some(&mut p), Some(&mut n)) {
            return e.code();
        }
        if n as usize > MAX_INPUT {
            return E_INVALIDARG;
        }
        if p.is_null() || n == 0 {
            vec![]
        } else {
            std::slice::from_raw_parts(p, n as usize).to_vec()
        }
    };
    let t = (flags & DMO_INPUT_DATA_BUFFERF_TIME.0 as u32 != 0).then_some(time);
    let mut s = o.lock();
    if !s.ready() {
        return DMO_E_TYPE_NOT_SET;
    }
    if !s.accepts() {
        return DMO_E_NOTACCEPTING;
    }
    match s.push(&data, t) {
        Ok(()) => S_OK,
        Err(hr) if hr == E_INVALIDARG => E_INVALIDARG,
        Err(_) => DMO_E_NOTACCEPTING,
    }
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
    let Some(buffer) = (*b.pBuffer).clone() else {
        let s = o.lock();
        if !s.ready() {
            return DMO_E_TYPE_NOT_SET;
        }
        if s.has_output() {
            b.dwStatus = DMO_OUTPUT_DATA_BUFFERF_INCOMPLETE.0 as u32;
        }
        return S_FALSE;
    };
    if !o.lock().ready() {
        return DMO_E_TYPE_NOT_SET;
    }
    let (mut p, mut cur) = (std::ptr::null_mut(), 0u32);
    // The caller's buffer is queried and its length set without our lock held; only the
    // conversion into its memory runs under our lock.
    // SAFETY: COM calls on the caller's buffer; output goes after its current data.
    let more = unsafe {
        let Ok(max) = buffer.GetMaxLength() else {
            return E_FAIL;
        };
        if let Err(e) = buffer.GetBufferAndLength(Some(&mut p), Some(&mut cur)) {
            return e.code();
        }
        if p.is_null() || cur > max {
            return E_FAIL;
        }
        let dst = std::slice::from_raw_parts_mut(p.add(cur as usize), (max - cur) as usize);
        let (r, more) = {
            let mut s = o.lock();
            let r = s.pull(dst);
            (r, s.has_output())
        };
        let (n, t, d) = match r {
            Ok(None) => return S_FALSE,
            Err(hr) if hr == MF_E_BUFFERTOOSMALL => return E_INVALIDARG,
            Err(hr) => return hr,
            Ok(Some(r)) => r,
        };
        let _ = buffer.SetLength(cur + n as u32);
        b.rtTimestamp = t;
        b.rtTimelength = d;
        more
    };
    b.dwStatus = (DMO_OUTPUT_DATA_BUFFERF_SYNCPOINT.0
        | DMO_OUTPUT_DATA_BUFFERF_TIME.0
        | DMO_OUTPUT_DATA_BUFFERF_TIMELENGTH.0) as u32;
    if more {
        b.dwStatus |= DMO_OUTPUT_DATA_BUFFERF_INCOMPLETE.0 as u32;
    }
    S_OK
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
    GetInputType: dmo_available,
    GetOutputType: dmo_available,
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

// ---- IPropertyBag, IPropertyStore (no properties: reads find nothing, writes are accepted) ----

#[repr(C)]
struct BagVtbl {
    base: IUnknown_Vtbl,
    read: unsafe extern "system" fn(*mut c_void, *const u16, *mut c_void, *mut c_void) -> HRESULT,
    write: unsafe extern "system" fn(*mut c_void, *const u16, *const c_void) -> HRESULT,
}

unsafe extern "system" fn bag_read(
    _: *mut c_void,
    name: *const u16,
    var: *mut c_void,
    _: *mut c_void,
) -> HRESULT {
    if name.is_null() || var.is_null() {
        return E_POINTER;
    }
    E_INVALIDARG
}

unsafe extern "system" fn bag_write(
    _: *mut c_void,
    name: *const u16,
    var: *const c_void,
) -> HRESULT {
    if name.is_null() || var.is_null() {
        return E_POINTER;
    }
    S_OK
}

static BAG_VTBL: BagVtbl = BagVtbl {
    base: IUnknown_Vtbl {
        QueryInterface: bag_qi,
        AddRef: bag_add,
        Release: bag_rel,
    },
    read: bag_read,
    write: bag_write,
};

#[repr(C)]
struct StoreVtbl {
    base: IUnknown_Vtbl,
    get_count: unsafe extern "system" fn(*mut c_void, *mut u32) -> HRESULT,
    get_at: unsafe extern "system" fn(*mut c_void, u32, *mut c_void) -> HRESULT,
    get_value: unsafe extern "system" fn(*mut c_void, *const c_void, *mut c_void) -> HRESULT,
    set_value: unsafe extern "system" fn(*mut c_void, *const c_void, *const c_void) -> HRESULT,
    commit: unsafe extern "system" fn(*mut c_void) -> HRESULT,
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

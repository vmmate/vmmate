//! `CLSID_CWMADecMediaObject` and `CLSID_CWMVDecMediaObject`: the Windows Media Audio (v1, v2,
//! Pro) and Video (WMV1, WMV2) decoders, each one object with a Media Foundation
//! transform face (IMFTransform), a DirectX Media Object face (IMediaObject, which DirectShow's
//! DMO wrapper and the Windows Media Format SDK use) and property faces (IPropertyBag,
//! IPropertyStore), aggregatable. Both faces drive one stream state. Decoding is the engine's
//! LGPL FFmpeg subset (`native::Ffdec`, reached through the engine glue); this code only moves
//! bytes and converts decoded pictures (`crate::color`) into the output layout.
//!
//! Behaviour from Microsoft's documentation of the two decoders and of IMediaObject; Wine's mf
//! transform tests (test_wma_decoder*, test_wmv_decoder*) are the oracle for the details that
//! documentation leaves open (each face's error order, type lists, sizes and timestamps).

use super::native::Ffdec;
use super::wmtypes::*;
use crate::abi::ffdec;
use crate::color::{self, Format, Frame, FrameMut, Options};
use std::collections::VecDeque;
use std::ffi::c_void;
use std::mem::offset_of;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, MutexGuard};
use windows::Win32::Foundation::{
    E_FAIL, E_INVALIDARG, E_NOINTERFACE, E_NOTIMPL, E_OUTOFMEMORY, E_POINTER, S_FALSE, S_OK,
};
use windows::Win32::Media::DxMediaObjects::*;
use windows::Win32::Media::MediaFoundation::*;
use windows_core::{GUID, HRESULT, IUnknown, IUnknown_Vtbl, Interface};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Wma,
    Wmv,
    /// MPEG-4 Part 2 (Microsoft's MP4SDecd), under VMMATE_MEDIA_GAPS=1.
    Mpeg4,
}

impl Kind {
    fn video(self) -> bool {
        self != Kind::Wma
    }

    fn video_inputs(self) -> &'static [GUID] {
        match self {
            Kind::Mpeg4 => &MPEG4_INPUTS,
            _ => &WMV_INPUTS,
        }
    }

    fn video_accepted(self) -> fn(&GUID) -> bool {
        match self {
            Kind::Mpeg4 => mpeg4_accepted,
            _ => wmv_accepted,
        }
    }
}

const IID_IPROPERTY_BAG: GUID = GUID::from_u128(0x55272a00_42cb_11ce_8135_00aa004bb851);
const IID_IPROPERTY_STORE: GUID = GUID::from_u128(0x886d8eeb_8cf2_4446_8d02_cdba1dbdcf99);

/// Largest input packet or sample taken (bytes).
const MAX_INPUT: usize = 16 << 20;

// ---- stream state ----

enum In {
    A(AudioIn),
    V(VideoIn),
}

enum Out {
    A(AudioOut),
    V(VideoOut),
}

/// A type as the caller set it, for the face that set it to read back.
enum Set {
    Mf(IMFMediaType),
    Dmo(DmoType),
}

struct State {
    input: Option<(In, Set)>,
    output: Option<(Out, Set)>,
    dec: Option<Ffdec>,
    /// End of stream was asked for: audio sends it once its buffered packets are in; the
    /// decoder is flushed before more input.
    drained: bool,
    /// The decoder was told the stream ended.
    eos_sent: bool,
    /// Audio: input samples not yet cut into packets, and their bytes.
    pending: VecDeque<Vec<u8>>,
    pending_bytes: usize,
    /// Audio (MFT face): the last input sample, held until its data is consumed (as Windows'
    /// decoder holds it).
    held: Option<IMFSample>,
    /// Audio: whole compressed packets not yet given to the decoder (from `queue_pos`).
    queue: Vec<u8>,
    queue_pos: usize,
    /// Audio output timeline: the first input's time (0 without one) and samples written since.
    base: Option<i64>,
    samples: u64,
    /// Audio: the decoded frame being written out (from `pcm_pos`).
    pcm: Vec<u8>,
    pcm_pos: usize,
    /// Video: the decoded 4:2:0 picture before conversion.
    scratch: Vec<u8>,
    /// Video, RGB through the MFT face: Windows' decoder fixes the row order at its first RGB
    /// picture from the sign of the last stride an output type gave (bottom-up when negative)
    /// and keeps it for the object's life, whatever later types say (Wine's test_wmv_decoder
    /// records this); `last_negative` is that sign.
    rgb_bottom_up: Option<bool>,
    last_negative: bool,
}

impl State {
    fn new() -> State {
        State {
            input: None,
            output: None,
            dec: None,
            drained: false,
            eos_sent: false,
            pending: VecDeque::new(),
            pending_bytes: 0,
            held: None,
            queue: vec![],
            queue_pos: 0,
            base: None,
            samples: 0,
            pcm: vec![],
            pcm_pos: 0,
            scratch: vec![],
            rgb_bottom_up: None,
            last_negative: false,
        }
    }

    fn ready(&self) -> bool {
        self.input.is_some() && self.output.is_some()
    }

    fn audio(&self) -> Option<(&AudioIn, &AudioOut)> {
        match (&self.input, &self.output) {
            (Some((In::A(i), _)), Some((Out::A(o), _))) => Some((i, o)),
            _ => None,
        }
    }

    fn video(&self) -> Option<(&VideoIn, &VideoOut)> {
        match (&self.input, &self.output) {
            (Some((In::V(i), _)), Some((Out::V(o), _))) => Some((i, o)),
            _ => None,
        }
    }

    /// Drops buffered data and decoded frames (flush, discontinuity of the timeline).
    fn reset_stream(&mut self) {
        if let Some(d) = self.dec.as_mut() {
            d.flush();
        }
        self.drained = false;
        self.eos_sent = false;
        self.pending.clear();
        self.pending_bytes = 0;
        self.held = None;
        self.queue.clear();
        self.queue_pos = 0;
        self.base = None;
        self.samples = 0;
        self.pcm.clear();
        self.pcm_pos = 0;
    }

    /// A type changed: the decoder is made again for the new pair.
    fn types_changed(&mut self) {
        self.reset_stream();
        self.dec = None;
    }

    fn set_input(&mut self, i: In, set: Set) {
        let keep = match (&i, &self.output) {
            (In::A(a), Some((Out::A(o), _))) => o.channels == a.channels && o.rate == a.rate,
            (In::V(_), Some((Out::V(_), _))) => true,
            _ => false,
        };
        if !keep {
            self.output = None;
        }
        self.input = Some((i, set));
        self.types_changed();
    }

    fn clear_input(&mut self) {
        self.input = None;
        self.output = None;
        self.types_changed();
    }

    fn set_output(&mut self, o: Option<(Out, Set)>) {
        self.output = o;
        self.types_changed();
    }

    fn decoder(&mut self) -> Result<&mut Ffdec, HRESULT> {
        if self.dec.is_none() {
            let p = match (&self.input, &self.output) {
                (Some((In::A(i), _)), Some((Out::A(o), _))) => ffdec::Create {
                    version: ffdec::VERSION,
                    codec: wma_codec(&i.subtype).ok_or(E_FAIL)?,
                    channels: i.channels,
                    rate: i.rate,
                    block_align: i.block_align,
                    bitrate: i.avg_bytes.saturating_mul(8).min(i32::MAX as u32),
                    out_channels: o.channels,
                    out_float: o.float as u32,
                    extra: i.extra.as_ptr() as usize as u64,
                    extra_len: i.extra.len() as u64,
                    ..Default::default()
                },
                (Some((In::V(i), _)), Some((Out::V(_), _))) => ffdec::Create {
                    version: ffdec::VERSION,
                    codec: video_codec(&i.subtype).ok_or(E_FAIL)?,
                    width: i.width,
                    height: i.height,
                    extra: i.extra.as_ptr() as usize as u64,
                    extra_len: i.extra.len() as u64,
                    ..Default::default()
                },
                _ => return Err(MF_E_TRANSFORM_TYPE_NOT_SET),
            };
            self.dec = Some(Ffdec::new(&p).ok_or(E_FAIL)?);
        }
        Ok(self.dec.as_mut().unwrap())
    }

    /// Whether more input is taken now.
    fn accepts(&mut self) -> bool {
        if let Some((i, _)) = self.audio() {
            // up to two packets' worth buffered
            let block = i.block_align as usize;
            return self.pending_bytes + self.queue.len() - self.queue_pos < 2 * block;
        }
        if self.video().is_some() {
            return !self.dec.as_mut().is_some_and(|d| d.peek().is_some());
        }
        true
    }

    /// Takes input bytes with their (time, duration). Ok(false): not accepted now.
    fn push(&mut self, data: &[u8], time: Option<(i64, i64)>) -> Result<bool, HRESULT> {
        if data.len() > MAX_INPUT {
            return Err(E_INVALIDARG);
        }
        let audio = self.audio().is_some();
        self.decoder()?;
        // A drain that reached the decoder ends with this input: flushed first (a drain still
        // waiting for buffered audio packets stays pending).
        if self.drained && self.eos_sent {
            self.drained = false;
            self.eos_sent = false;
            if let Some(d) = self.dec.as_mut() {
                d.flush();
            }
        }
        if audio {
            if self.base.is_none() {
                self.base = Some(time.map_or(0, |t| t.0));
                self.samples = 0;
            }
            self.pending_bytes += data.len();
            self.pending.push_back(data.to_vec());
            return Ok(true);
        }
        let Some(d) = self.dec.as_mut() else {
            return Err(E_FAIL);
        };
        match d.push(data, time) {
            ffdec::E_FULL => Ok(false),
            ffdec::E_ARGS => Err(E_INVALIDARG),
            // a packet that does not decode is consumed (the decoder resynchronises)
            ffdec::OK | ffdec::E_DATA => Ok(true),
            _ => Err(E_FAIL),
        }
    }

    /// End of stream: what the decoder holds comes out (audio: after its buffered packets).
    fn drain(&mut self) {
        let video = self.video().is_some();
        if let Some(d) = self.dec.as_mut() {
            self.drained = true;
            if video && !self.eos_sent {
                d.drain();
                self.eos_sent = true;
            }
        }
    }

    /// The next decoded frame, feeding buffered audio packets to the decoder as needed.
    fn next_frame(&mut self) -> Option<ffdec::Peek> {
        let block = self.audio().map(|(i, _)| i.block_align as usize);
        let d = self.dec.as_mut()?;
        loop {
            if let Some(p) = d.peek() {
                return Some(p);
            }
            let b = block?;
            if self.queue.len() - self.queue_pos < b {
                // Each input sample carries whole packets of the block alignment (as ASF
                // delivers them); one that does not is dropped, as Windows' decoder does.
                if let Some(sample) = self.pending.pop_front() {
                    self.pending_bytes -= sample.len();
                    if sample.len() % b == 0 {
                        if self.queue_pos > 0 {
                            self.queue.drain(..self.queue_pos);
                            self.queue_pos = 0;
                        }
                        self.queue.extend_from_slice(&sample);
                    }
                    continue;
                }
                self.held = None;
                if self.drained && !self.eos_sent {
                    d.drain();
                    self.eos_sent = true;
                    continue;
                }
                return None;
            }
            let packet = &self.queue[self.queue_pos..self.queue_pos + b];
            let r = d.push(packet, None);
            if r == ffdec::E_FULL {
                return None;
            }
            self.queue_pos += b;
        }
    }

    fn has_output(&mut self) -> bool {
        self.pcm_pos < self.pcm.len() || self.next_frame().is_some()
    }

    /// Writes decoded audio into `dst` (whole sample frames): (bytes, time, duration), or None
    /// when no output is ready.
    fn audio_out(&mut self, dst: &mut [u8]) -> Result<Option<(usize, i64, i64)>, HRESULT> {
        let Some((_, o)) = self.audio() else {
            return Err(MF_E_TRANSFORM_TYPE_NOT_SET);
        };
        let (block, rate) = (o.block() as usize, o.rate.max(1) as u64);
        while self.pcm_pos >= self.pcm.len() {
            let Some(p) = self.next_frame() else {
                return Ok(None);
            };
            let d = self.dec.as_mut().unwrap();
            let n = p.bytes as usize;
            self.pcm.resize(n, 0);
            self.pcm_pos = 0;
            match d.pop(Some(&mut self.pcm), 0, 0, 0) {
                Ok(w) => self.pcm.truncate(w - w % block),
                Err(_) => {
                    let _ = d.pop(None, 0, 0, 0);
                    self.pcm.clear();
                }
            }
        }
        let avail = self.pcm.len() - self.pcm_pos;
        let n = avail.min(dst.len() - dst.len() % block);
        if n == 0 {
            return Err(MF_E_BUFFERTOOSMALL);
        }
        dst[..n].copy_from_slice(&self.pcm[self.pcm_pos..self.pcm_pos + n]);
        self.pcm_pos += n;
        let base = self.base.unwrap_or(0);
        let at = |s: u64| base + (s as u128 * 10_000_000 / rate as u128) as i64;
        let frames = (n / block) as u64;
        let (start, end) = (at(self.samples), at(self.samples + frames));
        self.samples += frames;
        Ok(Some((n, start, end - start)))
    }

    /// Writes the next decoded picture into `dst` in the output layout: (bytes, time and
    /// duration when the input had them), or None when no picture is ready.
    fn video_out(&mut self, dst: &mut [u8]) -> Result<Option<Written>, HRESULT> {
        let Some((_, o)) = self.video() else {
            return Err(MF_E_TRANSFORM_TYPE_NOT_SET);
        };
        let o = *o;
        let from_dmo = matches!(self.output, Some((_, Set::Dmo(_))));
        let need = o.frame_bytes() as usize;
        let Some(format) = o.fmt().format else {
            return Err(E_FAIL);
        };
        loop {
            let Some(p) = self.next_frame() else {
                return Ok(None);
            };
            if dst.len() < need {
                return Err(MF_E_BUFFERTOOSMALL);
            }
            let (w, h) = (p.width as usize, p.height as usize);
            let (pitch, rows) = (w.next_multiple_of(2), h.next_multiple_of(2));
            let size = pitch * rows + pitch * rows / 2;
            self.scratch.clear();
            self.scratch.resize(size, 0);
            let d = self.dec.as_mut().unwrap();
            if d.pop(
                Some(&mut self.scratch),
                ffdec::I420,
                pitch as u32,
                rows as u32,
            )
            .is_err()
            {
                let _ = d.pop(None, 0, 0, 0);
                continue;
            }
            let time = (p.has_pts != 0).then_some((p.pts, p.duration));
            let src = Frame {
                data: &self.scratch,
                format: Format::I420,
                width: pitch,
                height: rows,
                stride: pitch as isize,
            };
            let stride = format.min_stride(o.width as usize) as isize;
            let bottom_up = if !format.is_rgb() {
                false
            } else if from_dmo {
                o.bottom_up
            } else {
                *self.rgb_bottom_up.get_or_insert(self.last_negative)
            };
            let mut out = FrameMut {
                data: &mut dst[..need],
                format,
                width: o.width as usize,
                height: o.height as usize,
                stride: if bottom_up { -stride } else { stride },
            };
            let scaled = (pitch, rows) != (o.width as usize, o.height as usize);
            let opts = Options {
                src_rect: Some((0, 0, w, h)),
                bilinear: scaled,
                ..Options::default()
            };
            // A picture that does not convert (odd geometry) is dropped.
            if color::convert(&src, &mut out, &opts).is_ok() {
                return Ok(Some((need, time)));
            }
        }
    }
}

/// An output write: bytes, and (time, duration) when known.
type Written = (usize, Option<(i64, i64)>);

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
    kind: Kind,
    attributes: Option<IMFAttributes>,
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

/// Creates a decoder of `kind`, aggregated by `outer` when it is not null (then `iid` must be
/// IUnknown and the inner unknown is returned).
///
/// # Safety
/// `out` is writable; `outer`, when not null, is a live IUnknown that outlives the object.
pub unsafe fn create(kind: Kind, outer: *mut c_void, iid: &GUID, out: *mut *mut c_void) -> HRESULT {
    if !outer.is_null() && *iid != IUnknown::IID {
        return windows::Win32::Foundation::CLASS_E_NOAGGREGATION;
    }
    let attributes = if kind.video() {
        let mut a = None;
        // SAFETY: out-pointer to a local.
        if let Err(e) = unsafe { MFCreateAttributes(&mut a, 2) } {
            return e.code();
        }
        let Some(a) = a else { return E_OUTOFMEMORY };
        // SAFETY: COM calls on the new store.
        unsafe {
            let _ = a.SetUINT32(&MF_LOW_LATENCY, 0);
            let _ = a.SetUINT32(&MFT_DECODER_EXPOSE_OUTPUT_TYPES_IN_NATIVE_ORDER, 0);
            // As Windows' decoder: D3D-aware. A device manager it is given is accepted and not
            // used; its samples are in system memory, which every consumer takes.
            let _ = a.SetUINT32(&MF_SA_D3D11_AWARE, 1);
            let _ = a.SetUINT32(&MF_SA_D3D_AWARE, 1);
        }
        Some(a)
    } else {
        None
    };
    let obj = Box::into_raw(Box::new(Obj {
        unk: &UNK_VTBL,
        mft: &MFT_VTBL,
        dmo: &DMO_VTBL,
        bag: &BAG_VTBL,
        store: &STORE_VTBL,
        refs: AtomicU32::new(1),
        outer: std::ptr::null_mut(),
        kind,
        attributes,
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
    let o = from_face!(this, mft);
    let s = o.lock();
    let mut i = MFT_INPUT_STREAM_INFO::default();
    let hr = if let Some((a, _)) = s.audio() {
        i.cbSize = a.block_align;
        i.cbAlignment = 1;
        S_OK
    } else if let Some((_, v)) = s.video() {
        i.cbSize = v.frame_bytes();
        i.cbAlignment = 1;
        S_OK
    } else {
        MF_E_TRANSFORM_TYPE_NOT_SET
    };
    // SAFETY: checked pointer (filled on errors too, as Windows does).
    unsafe { *info = i };
    hr
}

const WMV_OUT_FLAGS: u32 = (MFT_OUTPUT_STREAM_WHOLE_SAMPLES.0
    | MFT_OUTPUT_STREAM_SINGLE_SAMPLE_PER_BUFFER.0
    | MFT_OUTPUT_STREAM_DISCARDABLE.0) as u32;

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
    let o = from_face!(this, mft);
    let s = o.lock();
    let mut i = MFT_OUTPUT_STREAM_INFO::default();
    if o.kind.video() {
        i.dwFlags = WMV_OUT_FLAGS;
    }
    let hr = if let Some((a, out)) = s.audio() {
        i.cbSize = wma_frame_samples(&a.subtype) * out.block();
        i.cbAlignment = 1;
        S_OK
    } else if let Some((_, v)) = s.video() {
        i.cbSize = v.frame_bytes();
        i.cbAlignment = 1;
        S_OK
    } else {
        MF_E_TRANSFORM_TYPE_NOT_SET
    };
    // SAFETY: checked pointer (filled on errors too, as Windows does).
    unsafe { *info = i };
    hr
}

unsafe extern "system" fn mft_attributes(this: *mut c_void, out: *mut *mut c_void) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }
    match &from_face!(this, mft).attributes {
        // SAFETY: out checked; the clone's reference goes to the caller.
        Some(a) => unsafe {
            *out = a.clone().into_raw();
            S_OK
        },
        None => E_NOTIMPL,
    }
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
    this: *mut c_void,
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
    let r = match from_face!(this, mft).kind {
        Kind::Wma => mf_audio_input_available(index),
        k => mf_video_input_available(k.video_inputs(), index),
    };
    match r {
        Some(r) => mft_out(out, r),
        None => MF_E_NO_MORE_TYPES,
    }
}

unsafe extern "system" fn mft_out_available(
    this: *mut c_void,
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
    let o = from_face!(this, mft);
    let s = o.lock();
    let r = match &s.input {
        None => return MF_E_TRANSFORM_TYPE_NOT_SET,
        Some((In::A(i), _)) => mf_audio_output_available(i, index),
        // the MPEG-4 Part 2 MFT offers NV12 and YV12 only, the first two outputs
        Some((In::V(_), _)) if o.kind == Kind::Mpeg4 && index >= MPEG4_MFT_OUTPUTS.len() as u32 => {
            None
        }
        Some((In::V(i), _)) => mf_video_output_available(i, index),
    };
    match r {
        Some(r) => mft_out(out, r),
        None => MF_E_NO_MORE_TYPES,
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
    let mut s = o.lock();
    // SAFETY: a borrowed interface pointer from the caller.
    let Some(t) = (unsafe { IMFMediaType::from_raw_borrowed(&ty) }) else {
        if !test_only(flags) {
            s.clear_input();
        }
        return S_OK;
    };
    let i = match o.kind {
        Kind::Wma => audio_in_from_mf(t).map(In::A),
        k => video_in_from_mf(t, k.video_accepted()).map(In::V),
    };
    let i = match i {
        Ok(i) => i,
        Err(hr) => return hr,
    };
    if test_only(flags) {
        return S_OK;
    }
    match super::types::copy(t) {
        Ok(c) => s.set_input(i, Set::Mf(c)),
        Err(e) => return e.code(),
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
    let mut s = from_face!(this, mft).lock();
    let Some((input, _)) = &s.input else {
        return MF_E_TRANSFORM_TYPE_NOT_SET;
    };
    // SAFETY: a borrowed interface pointer from the caller.
    let Some(t) = (unsafe { IMFMediaType::from_raw_borrowed(&ty) }) else {
        if !test_only(flags) {
            s.set_output(None);
        }
        return S_OK;
    };
    let out = match input {
        In::A(i) => audio_out_from_mf(t, i).map(Out::A),
        In::V(i) => video_out_from_mf(t, i).map(Out::V),
    };
    let out = match out {
        Ok(o) => o,
        Err(hr) => return hr,
    };
    if test_only(flags) {
        return S_OK;
    }
    if let Out::V(VideoOut {
        given_stride: Some(g),
        ..
    }) = &out
    {
        s.last_negative = *g < 0;
    }
    match super::types::copy(t) {
        Ok(c) => s.set_output(Some((out, Set::Mf(c)))),
        Err(e) => return e.code(),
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
    let r = match &s.input {
        None => return MF_E_TRANSFORM_TYPE_NOT_SET,
        Some((In::A(_), Set::Mf(t))) => mf_audio_in_current(t),
        Some((In::V(_), Set::Mf(t))) => mf_video_in_current(t),
        Some((In::A(i), Set::Dmo(_))) => mf_audio_in(i),
        Some((In::V(i), Set::Dmo(_))) => mf_video_in(i),
    };
    mft_out(out, r)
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
    let r = match &s.output {
        None => return MF_E_TRANSFORM_TYPE_NOT_SET,
        Some((Out::A(_), Set::Mf(t))) => mf_audio_out_current(t),
        Some((Out::A(a), Set::Dmo(_))) => mf_audio_out(a),
        Some((Out::V(v), Set::Mf(t))) => mf_video_out(v, Some(t)),
        Some((Out::V(v), Set::Dmo(_))) => mf_video_out(v, None),
    };
    mft_out(out, r)
}

unsafe extern "system" fn mft_in_status(this: *mut c_void, id: u32, flags: *mut u32) -> HRESULT {
    if id != 0 {
        return MF_E_INVALIDSTREAMNUMBER;
    }
    if flags.is_null() {
        return E_POINTER;
    }
    let mut s = from_face!(this, mft).lock();
    if s.input.is_none() {
        return MF_E_TRANSFORM_TYPE_NOT_SET;
    }
    let ok = s.accepts();
    // SAFETY: checked pointer.
    unsafe {
        *flags = if ok {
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
    let mut s = from_face!(this, mft).lock();
    let ready = s.ready() && s.has_output();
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

unsafe extern "system" fn mft_bounds(_: *mut c_void, _: i64, _: i64) -> HRESULT {
    E_NOTIMPL
}

unsafe extern "system" fn mft_event(_: *mut c_void, _: u32, _: *mut c_void) -> HRESULT {
    E_NOTIMPL
}

unsafe extern "system" fn mft_message(
    this: *mut c_void,
    msg: MFT_MESSAGE_TYPE,
    _: usize,
) -> HRESULT {
    let mut s = from_face!(this, mft).lock();
    if msg == MFT_MESSAGE_COMMAND_FLUSH {
        s.reset_stream();
    } else if msg == MFT_MESSAGE_COMMAND_DRAIN {
        s.drain();
    }
    S_OK
}

/// A sample's bytes (one contiguous copy).
fn sample_bytes(sample: &IMFSample) -> windows_core::Result<Vec<u8>> {
    // SAFETY: COM calls; the buffer stays locked while copied.
    unsafe {
        let b = sample.ConvertToContiguousBuffer()?;
        let (mut p, mut n) = (std::ptr::null_mut(), 0u32);
        b.Lock(&mut p, None, Some(&mut n))?;
        let v = if p.is_null() || n as usize > MAX_INPUT {
            None
        } else {
            Some(std::slice::from_raw_parts(p, n as usize).to_vec())
        };
        let _ = b.Unlock();
        v.ok_or_else(|| E_INVALIDARG.into())
    }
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
    if flags != 0 {
        return E_INVALIDARG;
    }
    let mut s = from_face!(this, mft).lock();
    if !s.ready() {
        return MF_E_TRANSFORM_TYPE_NOT_SET;
    }
    // SAFETY: a borrowed interface pointer from the caller.
    let Some(sample) = (unsafe { IMFSample::from_raw_borrowed(&sample) }) else {
        return E_POINTER;
    };
    if !s.accepts() {
        return MF_E_NOTACCEPTING;
    }
    let data = match sample_bytes(sample) {
        Ok(d) => d,
        Err(e) => return e.code(),
    };
    // SAFETY: COM calls on the caller's sample.
    let time = unsafe {
        sample
            .GetSampleTime()
            .ok()
            .map(|t| (t, sample.GetSampleDuration().unwrap_or(0)))
    };
    match s.push(&data, time) {
        Ok(true) => {
            // Windows' WMA decoder keeps a reference to a sample of whole packets.
            if s.audio()
                .is_some_and(|(i, _)| data.len() % i.block_align as usize == 0)
            {
                s.held = Some(sample.clone());
            }
            S_OK
        }
        Ok(false) => MF_E_NOTACCEPTING,
        Err(hr) => hr,
    }
}

unsafe extern "system" fn mft_process_output(
    this: *mut c_void,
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
    let mut s = from_face!(this, mft).lock();
    if !s.ready() {
        return MF_E_TRANSFORM_TYPE_NOT_SET;
    }
    let Some(sample) = (*buf.pSample).clone() else {
        // no sample to fill (the decoders do not provide samples)
        buf.dwStatus = MFT_OUTPUT_DATA_BUFFER_NO_SAMPLE.0 as u32;
        return MF_E_TRANSFORM_NEED_MORE_INPUT;
    };
    // SAFETY: COM calls on the caller's sample; its buffer stays locked while written.
    unsafe {
        let buffer = match sample.GetBufferCount() {
            Ok(1) => sample.GetBufferByIndex(0),
            _ => sample.ConvertToContiguousBuffer(),
        };
        let Ok(buffer) = buffer else { return E_FAIL };
        let (mut p, mut max) = (std::ptr::null_mut(), 0u32);
        if let Err(e) = buffer.Lock(&mut p, Some(&mut max), None) {
            return e.code();
        }
        let dst: &mut [u8] = if p.is_null() {
            &mut []
        } else {
            std::slice::from_raw_parts_mut(p, max as usize)
        };
        let r = if s.audio().is_some() {
            s.audio_out(dst)
                .map(|r| r.map(|(n, t, d)| (n, Some((t, d)))))
        } else {
            s.video_out(dst)
        };
        let _ = buffer.Unlock();
        let (n, time) = match r {
            Err(hr) => return hr,
            Ok(None) => return MF_E_TRANSFORM_NEED_MORE_INPUT,
            Ok(Some(r)) => r,
        };
        let _ = buffer.SetCurrentLength(n as u32);
        let (t, d) = time.unwrap_or((0, 0));
        let _ = sample.SetSampleTime(t);
        let _ = sample.SetSampleDuration(d);
        let _ = sample.SetUINT32(&MFSampleExtension_CleanPoint, 1);
    }
    if s.has_output() {
        buf.dwStatus = MFT_OUTPUT_DATA_BUFFER_INCOMPLETE.0 as u32;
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

unsafe extern "system" fn dmo_out_info(this: *mut c_void, idx: u32, flags: *mut u32) -> HRESULT {
    if idx != 0 {
        return DMO_E_INVALIDSTREAMINDEX;
    }
    if flags.is_null() {
        return E_POINTER;
    }
    let f = match from_face!(this, dmo).kind {
        Kind::Wma => DMO_OUTPUT_STREAMF_WHOLE_SAMPLES.0,
        Kind::Wmv | Kind::Mpeg4 => {
            DMO_OUTPUT_STREAMF_WHOLE_SAMPLES.0
                | DMO_OUTPUT_STREAMF_SINGLE_SAMPLE_PER_BUFFER.0
                | DMO_OUTPUT_STREAMF_FIXED_SAMPLE_SIZE.0
                | DMO_OUTPUT_STREAMF_DISCARDABLE.0
        }
    };
    // SAFETY: checked pointer.
    unsafe { *flags = f as u32 };
    S_OK
}

unsafe extern "system" fn dmo_in_type(
    this: *mut c_void,
    idx: u32,
    index: u32,
    mt: *mut DMO_MEDIA_TYPE,
) -> HRESULT {
    if idx != 0 {
        return DMO_E_INVALIDSTREAMINDEX;
    }
    let t = match from_face!(this, dmo).kind {
        Kind::Wma => dmo_audio_input_available(index),
        k => dmo_video_input_available(k.video_inputs(), index),
    };
    let Some(t) = t else {
        return DMO_E_NO_MORE_ITEMS;
    };
    if mt.is_null() {
        return S_OK;
    }
    // SAFETY: the caller's structure.
    unsafe { t.write(mt) }
}

unsafe extern "system" fn dmo_out_type(
    this: *mut c_void,
    idx: u32,
    index: u32,
    mt: *mut DMO_MEDIA_TYPE,
) -> HRESULT {
    if idx != 0 {
        return DMO_E_INVALIDSTREAMINDEX;
    }
    let o = from_face!(this, dmo);
    if o.kind.video() && mt.is_null() {
        return S_OK;
    }
    let s = o.lock();
    let t = match &s.input {
        None => return DMO_E_TYPE_NOT_SET,
        Some((In::A(i), _)) => (index == 0).then(|| {
            dmo_audio_out(&AudioOut {
                float: false,
                channels: i.channels,
                rate: i.rate,
            })
        }),
        Some((In::V(i), _)) => dmo_video_output_available(i, index),
    };
    let Some(t) = t else {
        return DMO_E_NO_MORE_ITEMS;
    };
    if mt.is_null() {
        return S_OK;
    }
    // SAFETY: the caller's structure.
    unsafe { t.write(mt) }
}

unsafe extern "system" fn dmo_set_in(
    this: *mut c_void,
    idx: u32,
    mt: *const DMO_MEDIA_TYPE,
    flags: u32,
) -> HRESULT {
    if idx != 0 {
        return DMO_E_INVALIDSTREAMINDEX;
    }
    let o = from_face!(this, dmo);
    let mut s = o.lock();
    match o.kind {
        Kind::Wma => {
            if flags & CLEAR != 0 {
                if flags != CLEAR {
                    return E_INVALIDARG;
                }
                s.clear_input();
                return S_OK;
            }
            if mt.is_null() {
                return E_POINTER;
            }
            if flags & !TEST != 0 {
                return E_INVALIDARG;
            }
        }
        Kind::Wmv | Kind::Mpeg4 => {
            if mt.is_null() {
                if flags & CLEAR != 0 {
                    s.clear_input();
                    return S_OK;
                }
                return DMO_E_TYPE_NOT_ACCEPTED;
            }
        }
    }
    // SAFETY: the caller's structure.
    let Some(d) = (unsafe { DmoType::read(mt) }) else {
        return DMO_E_TYPE_NOT_ACCEPTED;
    };
    let i = match o.kind {
        Kind::Wma => audio_in_from_dmo(&d).map(In::A),
        k => video_in_from_dmo(&d, k.video_accepted()).map(In::V),
    };
    let Some(i) = i else {
        return DMO_E_TYPE_NOT_ACCEPTED;
    };
    if flags & TEST == 0 {
        s.set_input(i, Set::Dmo(d));
    }
    S_OK
}

unsafe extern "system" fn dmo_set_out(
    this: *mut c_void,
    idx: u32,
    mt: *const DMO_MEDIA_TYPE,
    flags: u32,
) -> HRESULT {
    if idx != 0 {
        return DMO_E_INVALIDSTREAMINDEX;
    }
    let o = from_face!(this, dmo);
    let mut s = o.lock();
    if o.kind == Kind::Wma {
        if flags & CLEAR != 0 {
            if flags != CLEAR {
                return E_INVALIDARG;
            }
            s.set_output(None);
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
        let Some(shape) = audio_out_shape_from_dmo(&d) else {
            return DMO_E_TYPE_NOT_ACCEPTED;
        };
        let Some((In::A(i), _)) = &s.input else {
            return DMO_E_TYPE_NOT_SET;
        };
        if shape.channels != i.channels || shape.rate != i.rate {
            return DMO_E_TYPE_NOT_ACCEPTED;
        }
        if flags & TEST == 0 {
            s.set_output(Some((Out::A(shape), Set::Dmo(d))));
        }
        return S_OK;
    }
    if mt.is_null() {
        if flags & CLEAR != 0 {
            s.set_output(None);
            return S_OK;
        }
        return E_POINTER;
    }
    let Some((In::V(i), _)) = &s.input else {
        return DMO_E_TYPE_NOT_SET;
    };
    // SAFETY: the caller's structure.
    let Some(d) = (unsafe { DmoType::read(mt) }) else {
        return DMO_E_TYPE_NOT_ACCEPTED;
    };
    let Some(v) = video_out_from_dmo(&d, i) else {
        return DMO_E_TYPE_NOT_ACCEPTED;
    };
    if flags & TEST == 0 {
        s.set_output(Some((Out::V(v), Set::Dmo(d))));
    }
    S_OK
}

unsafe extern "system" fn dmo_in_current(
    this: *mut c_void,
    idx: u32,
    mt: *mut DMO_MEDIA_TYPE,
) -> HRESULT {
    if idx != 0 {
        return DMO_E_INVALIDSTREAMINDEX;
    }
    let o = from_face!(this, dmo);
    if o.kind.video() && mt.is_null() {
        return E_POINTER;
    }
    let s = o.lock();
    let t = match &s.input {
        None => return DMO_E_TYPE_NOT_SET,
        Some((_, Set::Dmo(d))) => d.clone(),
        Some((In::A(i), Set::Mf(_))) => dmo_audio_in(i),
        Some((In::V(i), Set::Mf(_))) => dmo_video_in(i),
    };
    if mt.is_null() {
        return E_POINTER;
    }
    // SAFETY: the caller's structure.
    unsafe { t.write(mt) }
}

unsafe extern "system" fn dmo_out_current(
    this: *mut c_void,
    idx: u32,
    mt: *mut DMO_MEDIA_TYPE,
) -> HRESULT {
    if idx != 0 {
        return DMO_E_INVALIDSTREAMINDEX;
    }
    let o = from_face!(this, dmo);
    if o.kind.video() && mt.is_null() {
        return E_POINTER;
    }
    let s = o.lock();
    let t = match &s.output {
        None => return DMO_E_TYPE_NOT_SET,
        Some((_, Set::Dmo(d))) => d.clone(),
        Some((Out::A(a), Set::Mf(_))) => dmo_audio_out(a),
        Some((Out::V(v), Set::Mf(_))) => dmo_video_out(v),
    };
    if mt.is_null() {
        return E_POINTER;
    }
    // SAFETY: the caller's structure.
    unsafe { t.write(mt) }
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
    let n = match &s.input {
        None => return DMO_E_TYPE_NOT_SET,
        Some((In::A(i), _)) => i.block_align,
        Some((In::V(_), _)) => 0,
    };
    // SAFETY: checked pointers.
    unsafe { (*size, *lookahead, *align) = (n, 0, 1) };
    S_OK
}

unsafe extern "system" fn dmo_out_size(
    this: *mut c_void,
    idx: u32,
    size: *mut u32,
    align: *mut u32,
) -> HRESULT {
    let o = from_face!(this, dmo);
    let null = size.is_null() || align.is_null();
    if o.kind == Kind::Wma && null {
        return E_POINTER;
    }
    if idx != 0 {
        return DMO_E_INVALIDSTREAMINDEX;
    }
    if null {
        return E_POINTER;
    }
    let s = o.lock();
    let n = if let Some((i, a)) = s.audio() {
        wma_frame_samples(&i.subtype) * a.block()
    } else if let Some((_, v)) = s.video() {
        v.frame_bytes()
    } else {
        return DMO_E_TYPE_NOT_SET;
    };
    // SAFETY: checked pointers.
    unsafe { (*size, *align) = (n, 1) };
    S_OK
}

unsafe extern "system" fn dmo_get_latency(_: *mut c_void, _: u32, _: *mut i64) -> HRESULT {
    E_NOTIMPL
}

unsafe extern "system" fn dmo_set_latency(_: *mut c_void, _: u32, _: i64) -> HRESULT {
    E_NOTIMPL
}

unsafe extern "system" fn dmo_flush(this: *mut c_void) -> HRESULT {
    from_face!(this, dmo).lock().reset_stream();
    S_OK
}

unsafe extern "system" fn dmo_discontinuity(this: *mut c_void, idx: u32) -> HRESULT {
    if idx != 0 {
        return DMO_E_INVALIDSTREAMINDEX;
    }
    from_face!(this, dmo).lock().drain();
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
    let mut s = o.lock();
    if !s.ready() {
        return DMO_E_TYPE_NOT_SET;
    }
    if !s.accepts() {
        return DMO_E_NOTACCEPTING;
    }
    let (mut p, mut n) = (std::ptr::null_mut(), 0u32);
    // SAFETY: COM call with out-pointers to locals; the bytes are copied before returning.
    let data = unsafe {
        if let Err(e) = buffer.GetBufferAndLength(Some(&mut p), Some(&mut n)) {
            return e.code();
        }
        if n as usize > MAX_INPUT {
            return E_INVALIDARG;
        }
        if p.is_null() {
            vec![]
        } else {
            std::slice::from_raw_parts(p, n as usize).to_vec()
        }
    };
    // Video: the times as given (Windows' decoder carries them whether or not the flags say
    // they are valid); audio: when the flags say so.
    let has_time = flags & DMO_INPUT_DATA_BUFFERF_TIME.0 as u32 != 0;
    let has_length = flags & DMO_INPUT_DATA_BUFFERF_TIMELENGTH.0 as u32 != 0;
    let t = match o.kind {
        Kind::Wmv | Kind::Mpeg4 => Some((time, length)),
        Kind::Wma => has_time.then_some((time, if has_length { length } else { 0 })),
    };
    match s.push(&data, t) {
        Ok(true) => S_OK,
        Ok(false) => DMO_E_NOTACCEPTING,
        Err(hr) => hr,
    }
}

unsafe extern "system" fn dmo_process_output(
    this: *mut c_void,
    flags: u32,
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
    let mut s = from_face!(this, dmo).lock();
    if !s.ready() {
        return DMO_E_TYPE_NOT_SET;
    }
    b.dwStatus = 0;
    let Some(buffer) = (*b.pBuffer).clone() else {
        if !s.has_output() {
            return S_FALSE;
        }
        if flags & DMO_PROCESS_OUTPUT_DISCARD_WHEN_NO_BUFFER.0 as u32 != 0 {
            // drop one frame
            if s.pcm_pos < s.pcm.len() {
                s.pcm_pos = s.pcm.len();
            } else if s.next_frame().is_some()
                && let Some(d) = s.dec.as_mut()
            {
                let _ = d.pop(None, 0, 0, 0);
            }
            return S_OK;
        }
        b.dwStatus = DMO_OUTPUT_DATA_BUFFERF_INCOMPLETE.0 as u32;
        return S_FALSE;
    };
    let (mut p, mut cur) = (std::ptr::null_mut(), 0u32);
    // SAFETY: COM calls on the caller's buffer; output goes after its current data.
    unsafe {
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
        let r = if s.audio().is_some() {
            s.audio_out(dst)
                .map(|r| r.map(|(n, t, d)| (n, Some((t, d)))))
        } else {
            s.video_out(dst)
        };
        let (n, time) = match r {
            Ok(None) => return S_FALSE,
            Err(hr) if hr == MF_E_BUFFERTOOSMALL => return E_INVALIDARG,
            Err(hr) => return hr,
            Ok(Some(r)) => r,
        };
        let _ = buffer.SetLength(cur + n as u32);
        let (t, d) = time.unwrap_or((0, 0));
        b.rtTimestamp = t;
        b.rtTimelength = d;
    }
    b.dwStatus = (DMO_OUTPUT_DATA_BUFFERF_SYNCPOINT.0
        | DMO_OUTPUT_DATA_BUFFERF_TIME.0
        | DMO_OUTPUT_DATA_BUFFERF_TIMELENGTH.0) as u32;
    if s.has_output() {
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

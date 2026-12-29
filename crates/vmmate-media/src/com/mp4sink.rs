//! `CLSID_MFMPEG4SinkClassFactory`: the MPEG-4 media sink (`MFCreateMPEG4MediaSink`, and the
//! sink writer's MPEG-4 container). Written from Microsoft's Media Foundation documentation of
//! media sinks, stream sinks and the MPEG-4 file sink; Wine's mf (test_mpeg4_media_sink) and
//! mfreadwrite (sink writer) tests are the oracle for the details it leaves open.
//!
//! - The class object makes an `IMFSinkClassFactory` (the interface Wine's mf and mfreadwrite
//!   instantiate registered sinks through); its `CreateMediaSink(byte stream, video type, audio
//!   type)` makes a sink with stream sink 1 (H.264 video) and/or 2 (AAC audio).
//! - The sink: `IMFFinalizableMediaSink` (+ `IMFMediaSink`), `IMFMediaEventGenerator`,
//!   `IMFClockStateSink`, `IMFGetService`; rateless, streams can be added and removed until the
//!   first sample. Each stream sink: `IMFStreamSink` (+ `IMFMediaEventGenerator`) and
//!   `IMFMediaTypeHandler`.
//! - Clock start sends MEStreamSinkStarted and asks each stream for a sample
//!   (MEStreamSinkRequestSample); every sample taken asks for the next.
//! - Samples go to the byte stream as they arrive (`crate::mp4mux`: `ftyp`, one `mdat`); the
//!   movie box is written by `BeginFinalize`, which completes on Media Foundation's work queue.
//!
//! Object lifetime: a stream sink holds its sink (`GetMediaSink` works after `Shutdown`, as on
//! Windows) and the sink holds its stream sinks and its clock holds the sink, until `Shutdown`
//! releases them, which Media Foundation requires of every sink's owner.

use crate::mp4mux::{MuxError, Muxer, TrackKind};
use std::ffi::c_void;
use std::mem::offset_of;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, MutexGuard};
use windows::Win32::Foundation::{E_INVALIDARG, E_NOINTERFACE, E_OUTOFMEMORY, E_POINTER, S_OK};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows_core::{GUID, HRESULT, IUnknown, IUnknown_Vtbl, Interface};

/// CLSID_MFMPEG4SinkClassFactory (mfidl.idl).
pub const CLSID_MPEG4_SINK_FACTORY: GUID = GUID::from_u128(0xa22c4fc7_6e91_4e1d_89e9_53b2667b72ba);
/// IID_IMFSinkClassFactory (the interface registered sink factories are made through).
const IID_SINK_CLASS_FACTORY: GUID = GUID::from_u128(0x37aa1c3b_620f_477e_bef9_ac4aa85be95d);

/// Stream sink identifiers of the types given at creation (as Windows numbers them).
const VIDEO_ID: u32 = 1;
const AUDIO_ID: u32 = 2;
/// Stream sinks per sink (the muxer's track bound).
const MAX_STREAMS: usize = crate::mp4mux::MAX_TRACKS;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// # Safety
/// `p` is null or a live COM pointer of interface `T`.
unsafe fn borrowed<T: Interface>(p: &*mut c_void) -> Option<&T> {
    unsafe { T::from_raw_borrowed(p) }
}

// ---------------------------------------------------------------------------------------------
// the class object's product: IMFSinkClassFactory

#[repr(C)]
struct FactoryVtbl {
    base: IUnknown_Vtbl,
    create_media_sink: unsafe extern "system" fn(
        *mut c_void,
        *mut c_void,
        *mut c_void,
        *mut c_void,
        *mut *mut c_void,
    ) -> HRESULT,
}

#[repr(C)]
struct Factory {
    vtbl: &'static FactoryVtbl,
    refs: AtomicU32,
}

static FACTORY_VTBL: FactoryVtbl = FactoryVtbl {
    base: IUnknown_Vtbl {
        QueryInterface: factory_qi,
        AddRef: factory_add_ref,
        Release: factory_release,
    },
    create_media_sink: factory_create_sink,
};

/// The class object's instance: an IMFSinkClassFactory.
///
/// # Safety
/// `out` is writable.
pub unsafe fn create_factory(iid: &GUID, out: *mut *mut c_void) -> HRESULT {
    let f = Box::into_raw(Box::new(Factory {
        vtbl: &FACTORY_VTBL,
        refs: AtomicU32::new(1),
    })) as *mut c_void;
    // SAFETY: f is live with one reference, which the QI result replaces.
    unsafe {
        let hr = factory_qi(f, iid, out);
        factory_release(f);
        hr
    }
}

unsafe extern "system" fn factory_qi(
    this: *mut c_void,
    iid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    if out.is_null() || iid.is_null() {
        return E_POINTER;
    }
    // SAFETY: checked pointers; `this` is a live factory.
    unsafe {
        if *iid == IUnknown::IID || *iid == IID_SINK_CLASS_FACTORY {
            factory_add_ref(this);
            *out = this;
            S_OK
        } else {
            *out = std::ptr::null_mut();
            E_NOINTERFACE
        }
    }
}

unsafe extern "system" fn factory_add_ref(this: *mut c_void) -> u32 {
    // SAFETY: a live factory.
    unsafe { &*(this as *const Factory) }
        .refs
        .fetch_add(1, Ordering::Relaxed)
        + 1
}

unsafe extern "system" fn factory_release(this: *mut c_void) -> u32 {
    // SAFETY: a live factory.
    let n = unsafe { &*(this as *const Factory) }
        .refs
        .fetch_sub(1, Ordering::Release)
        - 1;
    if n == 0 {
        std::sync::atomic::fence(Ordering::Acquire);
        // SAFETY: the last reference.
        drop(unsafe { Box::from_raw(this as *mut Factory) });
    }
    n
}

unsafe extern "system" fn factory_create_sink(
    _this: *mut c_void,
    stream: *mut c_void,
    video: *mut c_void,
    audio: *mut c_void,
    out: *mut *mut c_void,
) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }
    // SAFETY: COM arguments: null or live interfaces.
    let (stream, video, audio) = unsafe {
        (
            borrowed::<IMFByteStream>(&stream).cloned(),
            borrowed::<IMFMediaType>(&video).cloned(),
            borrowed::<IMFMediaType>(&audio).cloned(),
        )
    };
    let Some(stream) = stream else {
        return E_POINTER;
    };
    // The file is written in place: the stream must take writes and seeks.
    // SAFETY: COM call on a live interface.
    let caps = unsafe { stream.GetCapabilities() }.unwrap_or(0);
    if caps & (MFBYTESTREAM_IS_WRITABLE | MFBYTESTREAM_IS_SEEKABLE)
        != (MFBYTESTREAM_IS_WRITABLE | MFBYTESTREAM_IS_SEEKABLE)
    {
        return E_INVALIDARG;
    }
    let mut streams = vec![];
    for (id, t) in [(VIDEO_ID, video), (AUDIO_ID, audio)] {
        if let Some(t) = t {
            match StreamType::from_type(&t) {
                Ok(_) => streams.push((id, t)),
                Err(hr) => return hr,
            }
        }
    }
    // SAFETY: out checked.
    unsafe { Sink::create(stream, streams, out) }
}

// ---------------------------------------------------------------------------------------------
// stream types

/// What a stream sink's type describes, as the muxer needs it.
#[derive(Clone)]
struct StreamType {
    major: GUID,
    track: TrackKind,
}

fn blob(t: &IMFMediaType, key: &GUID) -> Option<Vec<u8>> {
    // SAFETY: COM calls on a live type; the buffer is sized from the blob's size.
    unsafe {
        let n = t.GetBlobSize(key).ok()? as usize;
        if n > 1 << 20 {
            return None;
        }
        let mut v = vec![0u8; n];
        let mut got = 0u32;
        t.GetBlob(key, &mut v, Some(&mut got)).ok()?;
        v.truncate(got as usize);
        Some(v)
    }
}

impl StreamType {
    /// H.264 video or AAC audio; anything else is MF_E_INVALIDMEDIATYPE.
    fn from_type(t: &IMFMediaType) -> Result<StreamType, HRESULT> {
        // SAFETY: COM calls on a live type.
        unsafe {
            let major = t
                .GetGUID(&MF_MT_MAJOR_TYPE)
                .map_err(|_| MF_E_INVALIDMEDIATYPE)?;
            let sub = t
                .GetGUID(&MF_MT_SUBTYPE)
                .map_err(|_| MF_E_INVALIDMEDIATYPE)?;
            if major == MFMediaType_Video && sub == MFVideoFormat_H264 {
                let size = t.GetUINT64(&MF_MT_FRAME_SIZE).unwrap_or(0);
                return Ok(StreamType {
                    major,
                    track: TrackKind::H264 {
                        width: (size >> 32) as u32,
                        height: size as u32,
                        sequence_header: blob(t, &MF_MT_MPEG_SEQUENCE_HEADER)
                            .filter(|b| b.len() <= 64 << 10)
                            .unwrap_or_default(),
                    },
                });
            }
            if major == MFMediaType_Audio && sub == MFAudioFormat_AAC {
                let rate = t.GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND).unwrap_or(0);
                if rate == 0 || rate > 384_000 {
                    return Err(MF_E_INVALIDMEDIATYPE);
                }
                let channels = t.GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS).unwrap_or(2);
                let config =
                    blob(t, &MF_MT_USER_DATA).and_then(|u| crate::aac::user_data_config(&u, true));
                return Ok(StreamType {
                    major,
                    track: TrackKind::Aac {
                        rate,
                        channels,
                        config,
                        adts: t.GetUINT32(&MF_MT_AAC_PAYLOAD_TYPE).unwrap_or(0) == 1,
                        avg_bitrate: t
                            .GetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND)
                            .unwrap_or(0)
                            .saturating_mul(8),
                    },
                });
            }
            Err(MF_E_INVALIDMEDIATYPE)
        }
    }
}

/// A copy of a caller's type (the sink keeps its own).
fn copy_type(t: &IMFMediaType) -> windows_core::Result<IMFMediaType> {
    // SAFETY: COM calls on live types.
    unsafe {
        let c = MFCreateMediaType()?;
        t.CopyAllItems(&c)?;
        Ok(c)
    }
}

// ---------------------------------------------------------------------------------------------
// the sink

struct SinkState {
    shutdown: bool,
    /// Stream sinks in index order (each an owned reference).
    streams: Vec<StreamRef>,
    clock: Option<IMFPresentationClock>,
    /// From the first sample (or the finalize of an empty file) on: the muxer, and each track's
    /// stream id.
    mux: Option<(Muxer, Vec<u32>)>,
    finalized: bool,
    /// A write to the byte stream failed: the file is unusable, every later sample and the
    /// finalize fail with this.
    failed: Option<HRESULT>,
}

/// The byte stream. Its I/O runs under this lock only (which makes each seek + write one
/// step), never under the sink's state lock: the muxer reserves every write's offset under the
/// state lock, and the bytes go out afterwards here, so the app's byte stream never runs with
/// the state lock held. All writes are positioned, so the order they reach the file in does
/// not matter.
struct Writer {
    file: IMFByteStream,
}

/// One positioned write, planned under the state lock.
struct Write {
    at: u64,
    bytes: Vec<u8>,
}

/// An owned reference to a stream sink object.
struct StreamRef(*mut Stream);

// SAFETY: a COM reference to a free-threaded object (its state is behind mutexes).
unsafe impl Send for StreamRef {}

impl StreamRef {
    fn get(&self) -> &Stream {
        // SAFETY: the reference keeps the object alive.
        unsafe { &*self.0 }
    }
}

impl Drop for StreamRef {
    fn drop(&mut self) {
        // SAFETY: the reference this owns.
        unsafe { stream_release(self.0 as *mut c_void) };
    }
}

#[repr(C)]
struct Sink {
    sink_vtbl: &'static IMFFinalizableMediaSink_Vtbl,
    gen_vtbl: &'static IMFMediaEventGenerator_Vtbl,
    clock_vtbl: &'static IMFClockStateSink_Vtbl,
    svc_vtbl: &'static IMFGetService_Vtbl,
    refs: AtomicU32,
    events: IMFMediaEventQueue,
    state: Mutex<SinkState>,
    /// Lock order: `state` is never taken while `writer` is held.
    writer: Mutex<Writer>,
}

const GEN_OFF: usize = offset_of!(Sink, gen_vtbl);
const CLOCK_OFF: usize = offset_of!(Sink, clock_vtbl);
const SVC_OFF: usize = offset_of!(Sink, svc_vtbl);

/// # Safety
/// `p` is a face pointer of a live sink at `off`.
unsafe fn sink_at<'a>(p: *mut c_void, off: usize) -> &'a Sink {
    unsafe { &*((p as *mut u8).sub(off) as *const Sink) }
}

impl Sink {
    fn face(&self, off: usize) -> *mut c_void {
        (self as *const Sink as *mut u8).wrapping_add(off) as *mut c_void
    }

    fn base(&self) -> *mut c_void {
        self.face(0)
    }

    /// # Safety
    /// `out` is writable.
    unsafe fn create(
        file: IMFByteStream,
        types: Vec<(u32, IMFMediaType)>,
        out: *mut *mut c_void,
    ) -> HRESULT {
        // SAFETY: plain MF call.
        let events = match unsafe { MFCreateEventQueue() } {
            Ok(q) => q,
            Err(e) => return e.code(),
        };
        let sink = Box::into_raw(Box::new(Sink {
            sink_vtbl: &SINK_VTBL,
            gen_vtbl: &SINK_GEN_VTBL,
            clock_vtbl: &CLOCK_VTBL,
            svc_vtbl: &SVC_VTBL,
            refs: AtomicU32::new(1),
            events,
            state: Mutex::new(SinkState {
                shutdown: false,
                streams: vec![],
                clock: None,
                mux: None,
                finalized: false,
                failed: None,
            }),
            writer: Mutex::new(Writer { file }),
        }));
        // SAFETY: the new sink, one reference (ours).
        let s = unsafe { &*sink };
        for (id, t) in types {
            let r = Stream::create(s, id, &t);
            match r {
                Ok(st) => lock(&s.state).streams.push(st),
                Err(hr) => {
                    // SAFETY: drop our reference (streams made so far hold their own).
                    let _ = unsafe { shutdown_sink(s) };
                    unsafe { sink_release(s.base()) };
                    return hr;
                }
            }
        }
        // SAFETY: the caller's reference replaces ours.
        unsafe { *out = s.base() };
        S_OK
    }
}

/// Shuts the sink down: its queues, its streams' queues, the clock link, and the references
/// that keep the objects alive in a cycle.
///
/// # Safety
/// `s` is live.
unsafe fn shutdown_sink(s: &Sink) -> HRESULT {
    let (streams, clock) = {
        let mut st = lock(&s.state);
        if st.shutdown {
            return MF_E_SHUTDOWN;
        }
        st.shutdown = true;
        (std::mem::take(&mut st.streams), st.clock.take())
    };
    // SAFETY: COM calls on live objects, made without our lock.
    unsafe {
        let _ = s.events.Shutdown();
        if let Some(c) = clock {
            let _ = c.RemoveClockStateSink(&clock_face(s));
        }
    }
    for st in &streams {
        st.get().shut();
    }
    // `streams` drops here: their references go, which releases the sink references they hold
    // only when nothing else holds them.
    drop(streams);
    S_OK
}

/// A new reference to the sink's clock state sink face.
fn clock_face(s: &Sink) -> IMFClockStateSink {
    // SAFETY: a live sink: the new reference is handed to the interface wrapper, whose drop
    // releases it.
    unsafe {
        sink_add_ref(s.base());
        IMFClockStateSink::from_raw(s.face(CLOCK_OFF))
    }
}

unsafe extern "system" fn sink_qi(
    this: *mut c_void,
    iid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    if out.is_null() || iid.is_null() {
        return E_POINTER;
    }
    // SAFETY: checked pointers; `this` is the sink's base face.
    unsafe {
        let s = sink_at(this, 0);
        let iid = *iid;
        let face = if iid == IUnknown::IID
            || iid == IMFMediaSink::IID
            || iid == IMFFinalizableMediaSink::IID
        {
            s.base()
        } else if iid == IMFMediaEventGenerator::IID {
            s.face(GEN_OFF)
        } else if iid == IMFClockStateSink::IID {
            s.face(CLOCK_OFF)
        } else if iid == IMFGetService::IID {
            s.face(SVC_OFF)
        } else {
            *out = std::ptr::null_mut();
            return E_NOINTERFACE;
        };
        s.refs.fetch_add(1, Ordering::Relaxed);
        *out = face;
        S_OK
    }
}

unsafe extern "system" fn sink_add_ref(this: *mut c_void) -> u32 {
    // SAFETY: the base face of a live sink.
    unsafe { sink_at(this, 0) }
        .refs
        .fetch_add(1, Ordering::Relaxed)
        + 1
}

unsafe extern "system" fn sink_release(this: *mut c_void) -> u32 {
    // SAFETY: the base face of a live sink.
    let n = unsafe { sink_at(this, 0) }
        .refs
        .fetch_sub(1, Ordering::Release)
        - 1;
    if n == 0 {
        std::sync::atomic::fence(Ordering::Acquire);
        // SAFETY: the last reference.
        let b = unsafe { Box::from_raw(this as *mut Sink) };
        // SAFETY: plain COM call.
        unsafe {
            let _ = b.events.Shutdown();
        }
        drop(b);
    }
    n
}

macro_rules! thunks {
    ($off:expr, $qi:ident, $add:ident, $rel:ident) => {
        unsafe extern "system" fn $qi(
            this: *mut c_void,
            iid: *const GUID,
            out: *mut *mut c_void,
        ) -> HRESULT {
            // SAFETY: a face of a live sink.
            unsafe { sink_qi(sink_at(this, $off).base(), iid, out) }
        }
        unsafe extern "system" fn $add(this: *mut c_void) -> u32 {
            // SAFETY: a face of a live sink.
            unsafe { sink_add_ref(sink_at(this, $off).base()) }
        }
        unsafe extern "system" fn $rel(this: *mut c_void) -> u32 {
            // SAFETY: a face of a live sink.
            unsafe { sink_release(sink_at(this, $off).base()) }
        }
    };
}
thunks!(GEN_OFF, gen_qi, gen_add_ref, gen_release);
thunks!(CLOCK_OFF, clock_qi, clock_add_ref, clock_release);
thunks!(SVC_OFF, svc_qi, svc_add_ref, svc_release);

unsafe extern "system" fn sink_characteristics(this: *mut c_void, flags: *mut u32) -> HRESULT {
    if flags.is_null() {
        return E_POINTER;
    }
    // SAFETY: a live sink; checked pointer.
    unsafe {
        if lock(&sink_at(this, 0).state).shutdown {
            return MF_E_SHUTDOWN;
        }
        *flags = MEDIASINK_RATELESS;
    }
    S_OK
}

unsafe extern "system" fn sink_add_stream(
    this: *mut c_void,
    id: u32,
    ty: *mut c_void,
    out: *mut *mut c_void,
) -> HRESULT {
    // SAFETY: a live sink.
    let s = unsafe { sink_at(this, 0) };
    if lock(&s.state).shutdown {
        return MF_E_SHUTDOWN;
    }
    if out.is_null() {
        return E_POINTER;
    }
    // SAFETY: out checked; ty null or a live type.
    unsafe {
        *out = std::ptr::null_mut();
        let Some(t) = borrowed::<IMFMediaType>(&ty).cloned() else {
            return E_INVALIDARG;
        };
        {
            let st = lock(&s.state);
            if st.streams.iter().any(|x| x.get().id == id) {
                return MF_E_STREAMSINK_EXISTS;
            }
            if st.mux.is_some() || st.finalized {
                return MF_E_INVALIDREQUEST;
            }
            if st.streams.len() >= MAX_STREAMS {
                return E_OUTOFMEMORY;
            }
        }
        let new = match Stream::create(s, id, &t) {
            Ok(n) => n,
            Err(hr) => return hr,
        };
        let raw = new.0;
        let mut st = lock(&s.state);
        // re-checked under the lock (another thread may have added the same id meanwhile)
        if st.shutdown {
            drop(st);
            new.get().shut();
            return MF_E_SHUTDOWN;
        }
        let refused = if st.streams.iter().any(|x| x.get().id == id) {
            Some(MF_E_STREAMSINK_EXISTS)
        } else if st.mux.is_some() || st.finalized {
            Some(MF_E_INVALIDREQUEST)
        } else if st.streams.len() >= MAX_STREAMS {
            Some(E_OUTOFMEMORY)
        } else {
            None
        };
        if let Some(hr) = refused {
            drop(st);
            new.get().shut();
            return hr;
        }
        stream_add_ref(raw as *mut c_void);
        st.streams.push(new);
        *out = raw as *mut c_void;
    }
    S_OK
}

unsafe extern "system" fn sink_remove_stream(this: *mut c_void, id: u32) -> HRESULT {
    // SAFETY: a live sink.
    let s = unsafe { sink_at(this, 0) };
    let removed = {
        let mut st = lock(&s.state);
        if st.shutdown {
            return MF_E_SHUTDOWN;
        }
        let Some(i) = st.streams.iter().position(|x| x.get().id == id) else {
            return MF_E_INVALIDSTREAMNUMBER;
        };
        if st.mux.is_some() {
            return MF_E_INVALIDREQUEST;
        }
        st.streams.remove(i)
    };
    removed.get().shut();
    S_OK
}

unsafe extern "system" fn sink_stream_count(this: *mut c_void, n: *mut u32) -> HRESULT {
    if n.is_null() {
        return E_POINTER;
    }
    // SAFETY: a live sink; checked pointer.
    unsafe {
        let st = lock(&sink_at(this, 0).state);
        if st.shutdown {
            return MF_E_SHUTDOWN;
        }
        *n = st.streams.len() as u32;
    }
    S_OK
}

unsafe fn give_stream(st: &SinkState, which: Option<&StreamRef>, out: *mut *mut c_void) -> HRESULT {
    let _ = st;
    match which {
        Some(r) => {
            // SAFETY: a live stream; out checked by the caller.
            unsafe {
                stream_add_ref(r.0 as *mut c_void);
                *out = r.0 as *mut c_void;
            }
            S_OK
        }
        None => E_INVALIDARG,
    }
}

unsafe extern "system" fn sink_stream_by_index(
    this: *mut c_void,
    index: u32,
    out: *mut *mut c_void,
) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }
    // SAFETY: a live sink.
    let st = lock(unsafe { &sink_at(this, 0).state });
    if st.shutdown {
        return MF_E_SHUTDOWN;
    }
    match st.streams.get(index as usize) {
        // SAFETY: out checked.
        Some(r) => unsafe { give_stream(&st, Some(r), out) },
        None => MF_E_INVALIDINDEX,
    }
}

unsafe extern "system" fn sink_stream_by_id(
    this: *mut c_void,
    id: u32,
    out: *mut *mut c_void,
) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }
    // SAFETY: a live sink.
    let st = lock(unsafe { &sink_at(this, 0).state });
    if st.shutdown {
        return MF_E_SHUTDOWN;
    }
    match st.streams.iter().find(|x| x.get().id == id) {
        // SAFETY: out checked.
        Some(r) => unsafe { give_stream(&st, Some(r), out) },
        None => MF_E_INVALIDSTREAMNUMBER,
    }
}

unsafe extern "system" fn sink_set_clock(this: *mut c_void, clock: *mut c_void) -> HRESULT {
    // SAFETY: a live sink; clock null or a live presentation clock.
    let s = unsafe { sink_at(this, 0) };
    let new = unsafe { borrowed::<IMFPresentationClock>(&clock).cloned() };
    let old = {
        let mut st = lock(&s.state);
        if st.shutdown {
            return MF_E_SHUTDOWN;
        }
        std::mem::replace(&mut st.clock, new.clone())
    };
    // SAFETY: COM calls on live clocks, without our lock (a clock may call back).
    unsafe {
        if let Some(o) = old {
            let _ = o.RemoveClockStateSink(&clock_face(s));
        }
        if let Some(n) = new {
            if let Err(e) = n.AddClockStateSink(&clock_face(s)) {
                let mut st = lock(&s.state);
                if st.clock.as_ref() == Some(&n) {
                    st.clock = None;
                }
                return e.code();
            }
            // Shutdown (or another SetPresentationClock) may have run between the swap and the
            // registration: then this clock is no longer ours and must not keep the sink.
            let still = {
                let st = lock(&s.state);
                !st.shutdown && st.clock.as_ref() == Some(&n)
            };
            if !still {
                let _ = n.RemoveClockStateSink(&clock_face(s));
                if lock(&s.state).shutdown {
                    return MF_E_SHUTDOWN;
                }
            }
        }
    }
    S_OK
}

unsafe extern "system" fn sink_get_clock(this: *mut c_void, out: *mut *mut c_void) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }
    // SAFETY: a live sink; checked pointer.
    unsafe {
        let st = lock(&sink_at(this, 0).state);
        if st.shutdown {
            return MF_E_SHUTDOWN;
        }
        match &st.clock {
            Some(c) => {
                *out = c.clone().into_raw();
                S_OK
            }
            None => {
                *out = std::ptr::null_mut();
                MF_E_NO_CLOCK
            }
        }
    }
}

unsafe extern "system" fn sink_shutdown(this: *mut c_void) -> HRESULT {
    // SAFETY: a live sink.
    unsafe { shutdown_sink(sink_at(this, 0)) }
}

/// Writes `data` at `offset` of the byte stream.
fn write_at(file: &IMFByteStream, offset: u64, data: &[u8]) -> windows_core::Result<()> {
    // SAFETY: COM calls on a live byte stream with a live buffer.
    unsafe {
        file.SetCurrentPosition(offset)?;
        let mut done = 0usize;
        while done < data.len() {
            let chunk = &data[done..data.len().min(done + (1 << 30))];
            let n = file.Write(chunk)? as usize;
            if n == 0 {
                return Err(MF_E_INVALIDREQUEST.into());
            }
            done += n.min(chunk.len());
        }
    }
    Ok(())
}

fn mux_error(e: MuxError) -> HRESULT {
    match e {
        MuxError::TooLarge => E_OUTOFMEMORY,
        MuxError::Invalid => E_INVALIDARG,
        MuxError::Finished => MF_E_INVALIDREQUEST,
    }
}

/// Starts the file (the muxer) from the current streams; the header write to make, when this
/// call started it. Under the state lock: no I/O here.
fn start_file(st: &mut SinkState) -> Result<Option<Write>, HRESULT> {
    if st.mux.is_some() {
        return Ok(None);
    }
    let mut kinds = vec![];
    let mut ids = vec![];
    for r in &st.streams {
        kinds.push(lock(&r.get().ty).1.track.clone());
        ids.push(r.get().id);
    }
    let (m, header) = Muxer::new(kinds).map_err(mux_error)?;
    st.mux = Some((m, ids));
    Ok(Some(Write {
        at: 0,
        bytes: header.bytes,
    }))
}

/// Can the file still take samples or be finalized.
fn writable(st: &SinkState) -> Result<(), HRESULT> {
    if st.shutdown {
        return Err(MF_E_SHUTDOWN);
    }
    if let Some(hr) = st.failed {
        return Err(hr);
    }
    if st.finalized {
        return Err(MF_E_INVALIDREQUEST);
    }
    Ok(())
}

/// Ends the file: plans the header (if no sample came), the mdat size and the movie box. Under
/// the state lock: no I/O here.
fn finish_file(st: &mut SinkState) -> Result<Vec<Write>, HRESULT> {
    writable(st)?;
    let mut writes: Vec<Write> = start_file(st)?.into_iter().collect();
    st.finalized = true;
    let (m, _) = st.mux.as_mut().ok_or(MF_E_INVALIDREQUEST)?;
    let t = m.finish().map_err(mux_error)?;
    writes.push(Write {
        at: t.mdat_size_offset,
        bytes: t.mdat_size.to_vec(),
    });
    writes.push(Write {
        at: t.moov_offset,
        bytes: t.moov,
    });
    Ok(writes)
}

/// Sends planned writes to the byte stream (under the writer lock only). A failure puts the
/// sink in its failed state: the sample table already counts those bytes.
fn perform(s: &Sink, writes: &[Write], flush: bool) -> HRESULT {
    let r = {
        let w = lock(&s.writer);
        let mut r = Ok(());
        for x in writes {
            r = write_at(&w.file, x.at, &x.bytes);
            if r.is_err() {
                break;
            }
        }
        if r.is_ok() && flush {
            // SAFETY: COM call on a live byte stream.
            r = unsafe { w.file.Flush() };
        }
        r
    };
    match r {
        Ok(()) => S_OK,
        Err(e) => {
            let hr = e.code();
            let mut st = lock(&s.state);
            st.failed.get_or_insert(hr);
            hr
        }
    }
}

unsafe extern "system" fn sink_begin_finalize(
    this: *mut c_void,
    callback: *mut c_void,
    state: *mut c_void,
) -> HRESULT {
    // SAFETY: a live sink; callback/state null or live.
    let s = unsafe { sink_at(this, 0) };
    let (cb, state) = unsafe {
        (
            borrowed::<IMFAsyncCallback>(&callback).cloned(),
            borrowed::<IUnknown>(&state).cloned(),
        )
    };
    let planned = {
        let mut st = lock(&s.state);
        if st.shutdown {
            return MF_E_SHUTDOWN;
        }
        if st.finalized {
            return MF_E_INVALIDREQUEST;
        }
        finish_file(&mut st)
    };
    let hr = match planned {
        Ok(writes) => perform(s, &writes, true),
        Err(hr) => hr,
    };
    let Some(cb) = cb else {
        return hr;
    };
    // SAFETY: MF calls with live objects; the callback runs on a work queue thread.
    unsafe {
        let result = match MFCreateAsyncResult(None::<&IUnknown>, &cb, state.as_ref()) {
            Ok(r) => r,
            Err(e) => return e.code(),
        };
        let _ = result.SetStatus(hr);
        match MFInvokeCallback(&result) {
            Ok(()) => S_OK,
            Err(e) => e.code(),
        }
    }
}

unsafe extern "system" fn sink_end_finalize(_this: *mut c_void, result: *mut c_void) -> HRESULT {
    // SAFETY: result null or a live async result.
    match unsafe { borrowed::<IMFAsyncResult>(&result) } {
        // SAFETY: COM call on a live result.
        Some(r) => match unsafe { r.GetStatus() } {
            Ok(()) => S_OK,
            Err(e) => e.code(),
        },
        None => E_INVALIDARG,
    }
}

static SINK_VTBL: IMFFinalizableMediaSink_Vtbl = IMFFinalizableMediaSink_Vtbl {
    base__: IMFMediaSink_Vtbl {
        base__: IUnknown_Vtbl {
            QueryInterface: sink_qi,
            AddRef: sink_add_ref,
            Release: sink_release,
        },
        GetCharacteristics: sink_characteristics,
        AddStreamSink: sink_add_stream,
        RemoveStreamSink: sink_remove_stream,
        GetStreamSinkCount: sink_stream_count,
        GetStreamSinkByIndex: sink_stream_by_index,
        GetStreamSinkById: sink_stream_by_id,
        SetPresentationClock: sink_set_clock,
        GetPresentationClock: sink_get_clock,
        Shutdown: sink_shutdown,
    },
    BeginFinalize: sink_begin_finalize,
    EndFinalize: sink_end_finalize,
};

// the sink's event generator face: its own queue

unsafe extern "system" fn sgen_get(
    this: *mut c_void,
    flags: MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS,
    out: *mut *mut c_void,
) -> HRESULT {
    // SAFETY: a live sink.
    unsafe { queue_get(&sink_at(this, GEN_OFF).events, flags, out) }
}
unsafe extern "system" fn sgen_begin(
    this: *mut c_void,
    cb: *mut c_void,
    state: *mut c_void,
) -> HRESULT {
    // SAFETY: a live sink.
    unsafe { queue_begin(&sink_at(this, GEN_OFF).events, cb, state) }
}
unsafe extern "system" fn sgen_end(
    this: *mut c_void,
    result: *mut c_void,
    out: *mut *mut c_void,
) -> HRESULT {
    // SAFETY: a live sink.
    unsafe { queue_end(&sink_at(this, GEN_OFF).events, result, out) }
}
unsafe extern "system" fn sgen_queue(
    this: *mut c_void,
    met: u32,
    ext: *const GUID,
    hr: HRESULT,
    value: *const PROPVARIANT,
) -> HRESULT {
    // SAFETY: a live sink.
    unsafe { queue_put(&sink_at(this, GEN_OFF).events, met, ext, hr, value) }
}

static SINK_GEN_VTBL: IMFMediaEventGenerator_Vtbl = IMFMediaEventGenerator_Vtbl {
    base__: IUnknown_Vtbl {
        QueryInterface: gen_qi,
        AddRef: gen_add_ref,
        Release: gen_release,
    },
    GetEvent: sgen_get,
    BeginGetEvent: sgen_begin,
    EndGetEvent: sgen_end,
    QueueEvent: sgen_queue,
};

/// # Safety
/// `out` is null or writable.
unsafe fn queue_get(
    q: &IMFMediaEventQueue,
    flags: MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS,
    out: *mut *mut c_void,
) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }
    // SAFETY: COM call; out checked.
    unsafe {
        *out = std::ptr::null_mut();
        match q.GetEvent(flags.0) {
            Ok(e) => {
                *out = e.into_raw();
                S_OK
            }
            Err(e) => e.code(),
        }
    }
}

/// # Safety
/// `cb`, `state` null or live.
unsafe fn queue_begin(q: &IMFMediaEventQueue, cb: *mut c_void, state: *mut c_void) -> HRESULT {
    // SAFETY: borrowed COM arguments.
    unsafe {
        let cb = borrowed::<IMFAsyncCallback>(&cb);
        let state = borrowed::<IUnknown>(&state);
        match q.BeginGetEvent(cb, state) {
            Ok(()) => S_OK,
            Err(e) => e.code(),
        }
    }
}

/// # Safety
/// `result` null or live; `out` null or writable.
unsafe fn queue_end(q: &IMFMediaEventQueue, result: *mut c_void, out: *mut *mut c_void) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }
    // SAFETY: borrowed COM argument; out checked.
    unsafe {
        *out = std::ptr::null_mut();
        match q.EndGetEvent(borrowed::<IMFAsyncResult>(&result)) {
            Ok(e) => {
                *out = e.into_raw();
                S_OK
            }
            Err(e) => e.code(),
        }
    }
}

/// # Safety
/// `ext` and `value` null or valid.
unsafe fn queue_put(
    q: &IMFMediaEventQueue,
    met: u32,
    ext: *const GUID,
    hr: HRESULT,
    value: *const PROPVARIANT,
) -> HRESULT {
    let null = GUID::zeroed();
    let ext = if ext.is_null() {
        &null as *const GUID
    } else {
        ext
    };
    // SAFETY: valid pointers (an empty variant stands for a missing one).
    unsafe {
        let empty = PROPVARIANT::default();
        let v = if value.is_null() {
            &empty as *const _
        } else {
            value
        };
        match q.QueueEventParamVar(met, ext, hr, v) {
            Ok(()) => S_OK,
            Err(e) => e.code(),
        }
    }
}

// the clock state sink face

/// The streams' references, cloned under the lock (events are queued without it).
fn streams_of(s: &Sink) -> Vec<StreamRef> {
    let st = lock(&s.state);
    if st.shutdown {
        return vec![];
    }
    st.streams
        .iter()
        .map(|r| {
            stream_add_ref(r.0 as *mut c_void);
            StreamRef(r.0)
        })
        .collect()
}

fn each_stream(s: &Sink, events: &[MF_EVENT_TYPE]) -> HRESULT {
    for r in streams_of(s) {
        for e in events {
            r.get().event(*e, S_OK);
        }
    }
    S_OK
}

unsafe extern "system" fn clock_start(this: *mut c_void, _sys: i64, _offset: i64) -> HRESULT {
    // SAFETY: a live sink.
    let s = unsafe { sink_at(this, CLOCK_OFF) };
    each_stream(s, &[MEStreamSinkStarted, MEStreamSinkRequestSample])
}
unsafe extern "system" fn clock_stop(this: *mut c_void, _sys: i64) -> HRESULT {
    // SAFETY: a live sink.
    each_stream(unsafe { sink_at(this, CLOCK_OFF) }, &[MEStreamSinkStopped])
}
unsafe extern "system" fn clock_pause(this: *mut c_void, _sys: i64) -> HRESULT {
    // SAFETY: a live sink.
    each_stream(unsafe { sink_at(this, CLOCK_OFF) }, &[MEStreamSinkPaused])
}
unsafe extern "system" fn clock_restart(this: *mut c_void, _sys: i64) -> HRESULT {
    // SAFETY: a live sink.
    each_stream(
        unsafe { sink_at(this, CLOCK_OFF) },
        &[MEStreamSinkStarted, MEStreamSinkRequestSample],
    )
}
unsafe extern "system" fn clock_rate(_this: *mut c_void, _sys: i64, _rate: f32) -> HRESULT {
    S_OK // rateless
}

static CLOCK_VTBL: IMFClockStateSink_Vtbl = IMFClockStateSink_Vtbl {
    base__: IUnknown_Vtbl {
        QueryInterface: clock_qi,
        AddRef: clock_add_ref,
        Release: clock_release,
    },
    OnClockStart: clock_start,
    OnClockStop: clock_stop,
    OnClockPause: clock_pause,
    OnClockRestart: clock_restart,
    OnClockSetRate: clock_rate,
};

unsafe extern "system" fn svc_get(
    _this: *mut c_void,
    _service: *const GUID,
    _iid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    if !out.is_null() {
        // SAFETY: checked pointer.
        unsafe { *out = std::ptr::null_mut() };
    }
    MF_E_UNSUPPORTED_SERVICE
}

static SVC_VTBL: IMFGetService_Vtbl = IMFGetService_Vtbl {
    base__: IUnknown_Vtbl {
        QueryInterface: svc_qi,
        AddRef: svc_add_ref,
        Release: svc_release,
    },
    GetService: svc_get,
};

// ---------------------------------------------------------------------------------------------
// stream sinks

#[repr(C)]
struct Stream {
    vtbl: &'static IMFStreamSink_Vtbl,
    handler_vtbl: &'static IMFMediaTypeHandler_Vtbl,
    refs: AtomicU32,
    id: u32,
    /// The sink (an owned reference to its base face).
    sink: *mut c_void,
    events: IMFMediaEventQueue,
    /// The current type (the sink's own copy) and what it describes.
    ty: Mutex<(IMFMediaType, StreamType)>,
    removed: AtomicU32,
}

const HANDLER_OFF: usize = offset_of!(Stream, handler_vtbl);

/// # Safety
/// `p` is a face pointer of a live stream at `off`.
unsafe fn stream_at<'a>(p: *mut c_void, off: usize) -> &'a Stream {
    unsafe { &*((p as *mut u8).sub(off) as *const Stream) }
}

impl Stream {
    /// A new stream sink of `sink` (one reference, the caller's).
    fn create(sink: &Sink, id: u32, t: &IMFMediaType) -> Result<StreamRef, HRESULT> {
        let parsed = StreamType::from_type(t)?;
        let own = copy_type(t).map_err(|e| e.code())?;
        // SAFETY: plain MF call.
        let events = unsafe { MFCreateEventQueue() }.map_err(|e| e.code())?;
        // SAFETY: the stream keeps a reference to the live sink.
        unsafe { sink_add_ref(sink.base()) };
        let st = Box::into_raw(Box::new(Stream {
            vtbl: &STREAM_VTBL,
            handler_vtbl: &HANDLER_VTBL,
            refs: AtomicU32::new(1),
            id,
            sink: sink.base(),
            events,
            ty: Mutex::new((own, parsed)),
            removed: AtomicU32::new(0),
        }));
        Ok(StreamRef(st))
    }

    fn sink(&self) -> &Sink {
        // SAFETY: the stream's reference keeps the sink alive.
        unsafe { sink_at(self.sink, 0) }
    }

    fn event(&self, met: MF_EVENT_TYPE, hr: HRESULT) {
        // SAFETY: COM call on our queue.
        unsafe {
            let empty = PROPVARIANT::default();
            let _ = self
                .events
                .QueueEventParamVar(met.0 as u32, &GUID::zeroed(), hr, &empty);
        }
    }

    /// Removed from its sink or the sink shut down: no more events or samples.
    fn shut(&self) {
        self.removed.store(1, Ordering::Release);
        // SAFETY: COM call on our queue.
        unsafe {
            let _ = self.events.Shutdown();
        }
    }

    fn gone(&self) -> Option<HRESULT> {
        if lock(&self.sink().state).shutdown {
            return Some(MF_E_SHUTDOWN);
        }
        (self.removed.load(Ordering::Acquire) != 0).then_some(MF_E_STREAMSINK_REMOVED)
    }
}

fn stream_add_ref(this: *mut c_void) -> u32 {
    // SAFETY: the base face of a live stream.
    unsafe { stream_at(this, 0) }
        .refs
        .fetch_add(1, Ordering::Relaxed)
        + 1
}

unsafe extern "system" fn stream_add_ref_x(this: *mut c_void) -> u32 {
    stream_add_ref(this)
}

unsafe extern "system" fn stream_release(this: *mut c_void) -> u32 {
    // SAFETY: the base face of a live stream.
    let n = unsafe { stream_at(this, 0) }
        .refs
        .fetch_sub(1, Ordering::Release)
        - 1;
    if n == 0 {
        std::sync::atomic::fence(Ordering::Acquire);
        // SAFETY: the last reference.
        let b = unsafe { Box::from_raw(this as *mut Stream) };
        let sink = b.sink;
        // SAFETY: plain COM call; then our sink reference goes.
        unsafe {
            let _ = b.events.Shutdown();
        }
        drop(b);
        // SAFETY: the reference the stream held.
        unsafe { sink_release(sink) };
    }
    n
}

unsafe extern "system" fn stream_qi(
    this: *mut c_void,
    iid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    if out.is_null() || iid.is_null() {
        return E_POINTER;
    }
    // SAFETY: checked pointers; `this` is the stream's base face.
    unsafe {
        let iid = *iid;
        let face = if iid == IUnknown::IID
            || iid == IMFStreamSink::IID
            || iid == IMFMediaEventGenerator::IID
        {
            this
        } else if iid == IMFMediaTypeHandler::IID {
            (this as *mut u8).add(HANDLER_OFF) as *mut c_void
        } else {
            *out = std::ptr::null_mut();
            return E_NOINTERFACE;
        };
        stream_add_ref(this);
        *out = face;
        S_OK
    }
}

unsafe extern "system" fn st_get_event(
    this: *mut c_void,
    flags: MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS,
    out: *mut *mut c_void,
) -> HRESULT {
    // SAFETY: a live stream.
    unsafe { queue_get(&stream_at(this, 0).events, flags, out) }
}
unsafe extern "system" fn st_begin_event(
    this: *mut c_void,
    cb: *mut c_void,
    state: *mut c_void,
) -> HRESULT {
    // SAFETY: a live stream.
    unsafe { queue_begin(&stream_at(this, 0).events, cb, state) }
}
unsafe extern "system" fn st_end_event(
    this: *mut c_void,
    result: *mut c_void,
    out: *mut *mut c_void,
) -> HRESULT {
    // SAFETY: a live stream.
    unsafe { queue_end(&stream_at(this, 0).events, result, out) }
}
unsafe extern "system" fn st_queue_event(
    this: *mut c_void,
    met: u32,
    ext: *const GUID,
    hr: HRESULT,
    value: *const PROPVARIANT,
) -> HRESULT {
    // SAFETY: a live stream.
    unsafe { queue_put(&stream_at(this, 0).events, met, ext, hr, value) }
}

unsafe extern "system" fn st_get_sink(this: *mut c_void, out: *mut *mut c_void) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }
    // SAFETY: a live stream, whose sink lives while it does.
    unsafe {
        let s = stream_at(this, 0);
        sink_add_ref(s.sink);
        *out = s.sink;
    }
    S_OK
}

unsafe extern "system" fn st_get_id(this: *mut c_void, id: *mut u32) -> HRESULT {
    if id.is_null() {
        return E_POINTER;
    }
    // SAFETY: a live stream; checked pointer.
    unsafe { *id = stream_at(this, 0).id };
    S_OK
}

unsafe extern "system" fn st_get_handler(this: *mut c_void, out: *mut *mut c_void) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }
    // SAFETY: a live stream; checked pointer.
    unsafe {
        stream_add_ref(this);
        *out = (this as *mut u8).add(HANDLER_OFF) as *mut c_void;
    }
    S_OK
}

/// A sample's bytes (contiguous copy), time, duration and key-frame flag.
type SampleParts = (Vec<u8>, Option<i64>, Option<i64>, Option<bool>);

/// A sample's bytes (contiguous copy), times and key-frame flag.
fn sample_parts(sample: &IMFSample) -> windows_core::Result<SampleParts> {
    // SAFETY: COM calls on a live sample; the buffer stays locked while it is copied.
    unsafe {
        let time = sample.GetSampleTime().ok();
        let duration = sample.GetSampleDuration().ok();
        let key = sample
            .GetUINT32(&MFSampleExtension_CleanPoint)
            .ok()
            .map(|v| v != 0);
        let buffer = sample.ConvertToContiguousBuffer()?;
        let mut data = std::ptr::null_mut();
        let mut len = 0u32;
        buffer.Lock(&mut data, None, Some(&mut len))?;
        let bytes = if data.is_null() || len as usize > crate::mp4mux::MAX_SAMPLE_BYTES {
            None
        } else {
            Some(std::slice::from_raw_parts(data, len as usize).to_vec())
        };
        let _ = buffer.Unlock();
        let bytes = bytes.ok_or(windows_core::Error::from(E_OUTOFMEMORY))?;
        Ok((bytes, time, duration, key))
    }
}

unsafe extern "system" fn st_process_sample(this: *mut c_void, sample: *mut c_void) -> HRESULT {
    // SAFETY: a live stream; sample null or live.
    let s = unsafe { stream_at(this, 0) };
    let Some(sample) = (unsafe { borrowed::<IMFSample>(&sample).cloned() }) else {
        return E_POINTER;
    };
    if let Some(hr) = s.gone() {
        return hr;
    }
    let (data, time, duration, key) = match sample_parts(&sample) {
        Ok(p) => p,
        Err(e) => return e.code(),
    };
    // Under the state lock: the sample's place in the file is reserved and recorded; the bytes
    // (and the header, when this sample starts the file) go out after it is released.
    let mut writes = vec![];
    let hr = {
        let mut st = lock(&s.sink().state);
        if let Err(hr) = writable(&st) {
            return hr;
        }
        match start_file(&mut st) {
            Ok(h) => writes.extend(h),
            Err(hr) => return hr,
        }
        match st.mux.as_mut() {
            None => MF_E_INVALIDREQUEST,
            // a stream added after the file started has no track
            Some((m, ids)) => match ids.iter().position(|&i| i == s.id) {
                None => MF_E_INVALIDREQUEST,
                Some(track) => {
                    let at = m.payload_end();
                    match m.add_sample(track, &data, time, duration, key) {
                        Ok(bytes) => {
                            writes.push(Write { at, bytes });
                            S_OK
                        }
                        Err(e) => mux_error(e),
                    }
                }
            },
        }
    };
    let written = perform(s.sink(), &writes, false);
    if hr != S_OK {
        return hr;
    }
    if written != S_OK {
        return written;
    }
    s.event(MEStreamSinkRequestSample, S_OK);
    S_OK
}

unsafe extern "system" fn st_place_marker(
    this: *mut c_void,
    _ty: MFSTREAMSINK_MARKER_TYPE,
    _value: *const PROPVARIANT,
    context: *const PROPVARIANT,
) -> HRESULT {
    // SAFETY: a live stream.
    let s = unsafe { stream_at(this, 0) };
    if let Some(hr) = s.gone() {
        return hr;
    }
    // Samples are written as they come, so a marker is reached at once: its event carries the
    // caller's context.
    // SAFETY: context null or a valid variant.
    unsafe {
        queue_put(
            &s.events,
            MEStreamSinkMarker.0 as u32,
            std::ptr::null(),
            S_OK,
            context,
        )
    }
}

unsafe extern "system" fn st_flush(this: *mut c_void) -> HRESULT {
    // SAFETY: a live stream.
    match unsafe { stream_at(this, 0) }.gone() {
        Some(hr) => hr,
        None => S_OK, // nothing is held back
    }
}

static STREAM_VTBL: IMFStreamSink_Vtbl = IMFStreamSink_Vtbl {
    base__: IMFMediaEventGenerator_Vtbl {
        base__: IUnknown_Vtbl {
            QueryInterface: stream_qi,
            AddRef: stream_add_ref_x,
            Release: stream_release,
        },
        GetEvent: st_get_event,
        BeginGetEvent: st_begin_event,
        EndGetEvent: st_end_event,
        QueueEvent: st_queue_event,
    },
    GetMediaSink: st_get_sink,
    GetIdentifier: st_get_id,
    GetMediaTypeHandler: st_get_handler,
    ProcessSample: st_process_sample,
    PlaceMarker: st_place_marker,
    Flush: st_flush,
};

// the media type handler face

unsafe extern "system" fn h_qi(
    this: *mut c_void,
    iid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    // SAFETY: the handler face of a live stream.
    unsafe { stream_qi((this as *mut u8).sub(HANDLER_OFF) as *mut c_void, iid, out) }
}
unsafe extern "system" fn h_add_ref(this: *mut c_void) -> u32 {
    stream_add_ref((this as *mut u8).wrapping_sub(HANDLER_OFF) as *mut c_void)
}
unsafe extern "system" fn h_release(this: *mut c_void) -> u32 {
    // SAFETY: the handler face of a live stream.
    unsafe { stream_release((this as *mut u8).sub(HANDLER_OFF) as *mut c_void) }
}

/// Whether `t` has the stream's major type and subtype.
fn same_format(t: &IMFMediaType, cur: &IMFMediaType) -> bool {
    // SAFETY: COM calls on live types.
    unsafe {
        let g = |x: &IMFMediaType, k: &GUID| x.GetGUID(k).ok();
        g(t, &MF_MT_MAJOR_TYPE).is_some()
            && g(t, &MF_MT_MAJOR_TYPE) == g(cur, &MF_MT_MAJOR_TYPE)
            && g(t, &MF_MT_SUBTYPE) == g(cur, &MF_MT_SUBTYPE)
    }
}

unsafe extern "system" fn h_is_supported(
    this: *mut c_void,
    ty: *mut c_void,
    closest: *mut *mut c_void,
) -> HRESULT {
    // SAFETY: the handler face of a live stream; ty null or live.
    unsafe {
        if !closest.is_null() {
            *closest = std::ptr::null_mut();
        }
        let s = stream_at(this, HANDLER_OFF);
        let Some(t) = borrowed::<IMFMediaType>(&ty) else {
            return E_POINTER;
        };
        let cur = lock(&s.ty).0.clone();
        if same_format(t, &cur) {
            S_OK
        } else {
            MF_E_INVALIDMEDIATYPE
        }
    }
}

unsafe extern "system" fn h_count(_this: *mut c_void, n: *mut u32) -> HRESULT {
    if n.is_null() {
        return E_POINTER;
    }
    // SAFETY: checked pointer.
    unsafe { *n = 1 };
    S_OK
}

unsafe extern "system" fn h_by_index(
    this: *mut c_void,
    index: u32,
    out: *mut *mut c_void,
) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }
    if index > 0 {
        return MF_E_NO_MORE_TYPES;
    }
    // SAFETY: the handler face of a live stream; checked pointer.
    unsafe {
        let s = stream_at(this, HANDLER_OFF);
        *out = lock(&s.ty).0.clone().into_raw();
    }
    S_OK
}

unsafe extern "system" fn h_set_current(this: *mut c_void, ty: *mut c_void) -> HRESULT {
    // SAFETY: the handler face of a live stream; ty null or live.
    unsafe {
        let s = stream_at(this, HANDLER_OFF);
        let Some(t) = borrowed::<IMFMediaType>(&ty) else {
            return E_POINTER;
        };
        // The app's type is read (parsed, copied) with no lock held; the check that the file
        // has not started and the store happen under the sink's lock together.
        let parsed = match StreamType::from_type(t) {
            Ok(p) => p,
            Err(_) => return MF_E_INVALIDMEDIATYPE,
        };
        let own = match copy_type(t) {
            Ok(c) => c,
            Err(e) => return e.code(),
        };
        let st = lock(&s.sink().state);
        if st.mux.is_some() || st.finalized {
            return MF_E_INVALIDREQUEST;
        }
        let mut cur = lock(&s.ty);
        // same major type and subtype (the two formats the sink takes)
        let same = parsed.major == cur.1.major
            && std::mem::discriminant(&parsed.track) == std::mem::discriminant(&cur.1.track);
        if !same {
            return MF_E_INVALIDMEDIATYPE;
        }
        *cur = (own, parsed);
    }
    S_OK
}

unsafe extern "system" fn h_current(this: *mut c_void, out: *mut *mut c_void) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }
    // SAFETY: the handler face of a live stream; checked pointer.
    unsafe {
        let s = stream_at(this, HANDLER_OFF);
        *out = lock(&s.ty).0.clone().into_raw();
    }
    S_OK
}

unsafe extern "system" fn h_major(this: *mut c_void, major: *mut GUID) -> HRESULT {
    if major.is_null() {
        return E_POINTER;
    }
    // SAFETY: the handler face of a live stream; checked pointer.
    unsafe { *major = lock(&stream_at(this, HANDLER_OFF).ty).1.major };
    S_OK
}

static HANDLER_VTBL: IMFMediaTypeHandler_Vtbl = IMFMediaTypeHandler_Vtbl {
    base__: IUnknown_Vtbl {
        QueryInterface: h_qi,
        AddRef: h_add_ref,
        Release: h_release,
    },
    IsMediaTypeSupported: h_is_supported,
    GetMediaTypeCount: h_count,
    GetMediaTypeByIndex: h_by_index,
    SetCurrentMediaType: h_set_current,
    GetCurrentMediaType: h_current,
    GetMajorType: h_major,
};

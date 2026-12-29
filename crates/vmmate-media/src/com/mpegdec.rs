//! DirectShow's MPEG Video Decoder (quartz's `CLSID_CMpegVideoCodec` aggregates winegstreamer's
//! `wg_mpeg_video_decoder`, registered to this DLL): a transform filter from MPEG-1 video payload
//! (`MEDIASUBTYPE_MPEG1Payload`, `FORMAT_MPEGVideo`) to uncompressed video (YV12, YUY2, UYVY,
//! RGB24, RGB32, RGB565, RGB555). Pictures are decoded by Apple's decoder on the native side
//! (`abi::CREATE_MPEG_VIDEO`); this side splits the input into access units
//! (`crate::mpegvideo::AuSplitter`) and converts the pictures (`crate::color`). Written from
//! Microsoft's DirectShow documentation (transform filters, IMemInputPin, flushing, end of
//! stream, dynamic format changes on samples); Wine's quartz tests are the behavioural oracle.
//!
//! Locks: `control` serialises state changes; `stream` is held while a sample is processed
//! (Receive, EndOfStream), and is taken by Stop and BeginFlush only after the downstream
//! allocator was decommitted or the downstream pin flushed, so a waiting GetBuffer or Receive
//! returns first. `st`, `in_conn` and `out_conn` are short-held and never across a call into
//! another object.

use std::ffi::c_void;
use std::mem::offset_of;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use windows::Win32::Foundation::{
    CLASS_E_NOAGGREGATION, E_FAIL, E_NOINTERFACE, E_NOTIMPL, E_OUTOFMEMORY, E_POINTER,
    E_UNEXPECTED, S_FALSE, S_OK,
};
use windows::Win32::Media::DirectShow::{
    ALLOCATOR_PROPERTIES, FILTER_INFO, FILTER_STATE, IBaseFilter, IBaseFilter_Vtbl, IMediaFilter,
    IMediaFilter_Vtbl, IMediaSample_Vtbl, IMediaSeeking, IMediaSeeking_Vtbl, IMemAllocator,
    IMemAllocator_Vtbl, IMemInputPin, IMemInputPin_Vtbl, IPin, IPin_Vtbl, IQualityControl,
    IQualityControl_Vtbl, PIN_DIRECTION, PIN_INFO, PINDIR_INPUT, PINDIR_OUTPUT, Quality,
    VFW_E_ALREADY_CONNECTED, VFW_E_NO_ACCEPTABLE_TYPES, VFW_E_NO_ALLOCATOR, VFW_E_NO_TRANSPORT,
    VFW_E_NOT_CONNECTED, VFW_E_NOT_FOUND, VFW_E_NOT_STOPPED, VFW_E_TYPE_NOT_ACCEPTED,
    VFW_E_WRONG_STATE, VFW_S_NO_STOP_TIME,
};
use windows::Win32::Media::MediaFoundation::{
    AM_MEDIA_TYPE, CLSID_CMpegVideoCodec, CLSID_MemoryAllocator, FORMAT_MPEGVideo,
    MEDIASUBTYPE_MPEG1Payload, MEDIATYPE_Video,
};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, CoCreateInstance, IPersist, IPersist_Vtbl,
};
use windows_core::{BOOL, GUID, HRESULT, IUnknown, IUnknown_Vtbl, Interface, PCWSTR, PWSTR};

use super::dsbase::{
    Com, EnumPins, EnumTypes, copy_name, fits, is_partial, lock, mt_delete, mt_read, mt_write,
    read_wstr, task_string, vt, wide,
};
use super::native::NativeDecoder;
use crate::color::{self, Format, Frame, FrameMut, Options};
use crate::convert::Layout;
use crate::mpegvideo::{self, AuSplitter};
use crate::splitter::MediaType;
use crate::splitter::raw::{OutFormat, out_format, raw_video_types};

/// winegstreamer's class ID quartz's MPEG Video Decoder factory creates (quartz/decoder.c).
pub const CLSID_WG_MPEG_VIDEO_DECODER: GUID =
    GUID::from_u128(0x5ed2e5f6_bf3e_4180_83a4_4847cc5b4ea3);

const STATE_STOPPED: i32 = 0;
const STATE_PAUSED: i32 = 1;
const STATE_RUNNING: i32 = 2;

fn le32(b: &[u8], o: usize) -> u32 {
    b.get(o..o + 4)
        .map_or(0, |s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

/// What the input type says about the stream.
#[derive(Clone)]
struct InFormat {
    width: u32,
    height: u32,
    /// 100 ns per frame.
    avg: i64,
    ppm: (i32, i32),
    /// The sequence header (MPEG1VIDEOINFO's bSequenceHeader, MPEG2VIDEOINFO's
    /// dwSequenceHeader).
    seq: Vec<u8>,
    /// MPEG-2 video (MEDIASUBTYPE_MPEG2_VIDEO, taken only under VMMATE_MEDIA_GAPS=1).
    mpeg2: bool,
}

/// An MPEG1VIDEOINFO payload type this decoder takes.
fn in_format(m: &MediaType) -> Option<InFormat> {
    use crate::splitter::{FORMAT_MPEG2_VIDEO, SUBTYPE_MPEG2_VIDEO};
    let mpeg2 = m.sub == SUBTYPE_MPEG2_VIDEO && m.format_type == FORMAT_MPEG2_VIDEO;
    let mpeg1 =
        m.sub == MEDIASUBTYPE_MPEG1Payload.to_u128() && m.format_type == FORMAT_MPEGVideo.to_u128();
    // MPEG1VIDEOINFO: cbSequenceHeader at 92, the header at 96, BITMAPINFOHEADER at 48;
    // MPEG2VIDEOINFO: VIDEOINFOHEADER2 (BITMAPINFOHEADER at 72), cbSequenceHeader at 116, 132
    let (cb_at, hdr_at, bmi) = if mpeg2 { (116, 132, 72) } else { (92, 96, 48) };
    if m.major != MEDIATYPE_Video.to_u128()
        || !(mpeg1 || mpeg2 && crate::gaps())
        || m.format.len() < hdr_at
    {
        return None;
    }
    let f = &m.format;
    let cb = le32(f, cb_at) as usize;
    let seq = f.get(hdr_at..hdr_at.checked_add(cb)?)?.to_vec();
    let s = mpegvideo::find_sequence(&seq);
    let (w, h) = match s {
        Some(s) => (s.width, s.height),
        None => (le32(f, bmi + 4), (le32(f, bmi + 8) as i32).unsigned_abs()),
    };
    if w == 0 || h == 0 || w > mpegvideo::MAX_SIDE || h > mpegvideo::MAX_SIDE {
        return None;
    }
    let mut avg = i64::from_le_bytes(f[40..48].try_into().ok()?);
    if avg <= 0 {
        avg = s
            .and_then(|s| s.rate)
            .map_or(400_000, |(n, d)| (d as i64 * 10_000_000) / n.max(1) as i64);
    }
    Some(InFormat {
        width: w,
        height: h,
        avg,
        ppm: (le32(f, bmi + 24) as i32, le32(f, bmi + 28) as i32),
        seq,
        mpeg2,
    })
}

/// The output types for an input format, in offer order.
fn out_types(i: &InFormat) -> Vec<MediaType> {
    raw_video_types(i.width, i.height, i.avg, i.ppm)
}

// ---------------------------------------------------------------------------------------------
// The filter

#[repr(C)]
pub struct Dec {
    unk: &'static IUnknown_Vtbl,
    base: &'static IBaseFilter_Vtbl,
    outer: *mut c_void,
    refs: AtomicU32,
    input: Pin,
    output: Pin,
    st: Mutex<State>,
    control: Mutex<()>,
    flushing: AtomicBool,
    stream: Mutex<Streaming>,
}

struct State {
    state: i32,
    clock: Option<Com>,
    graph: *mut c_void,
    name: Vec<u16>,
}

/// The streaming state (under `Dec::stream`).
struct Streaming {
    native: Option<NativeDecoder>,
    split: AuSplitter,
    /// The input's sequence header goes in front of the first access unit after a start or
    /// flush that has none of its own.
    need_seq: bool,
    /// A downstream sample refused its length: nothing more is delivered until Stop or a flush.
    error: bool,
    last_time: Option<i64>,
    /// A format a downstream sample announced (dynamic format change).
    dynamic: Option<OutFormat>,
    discontinuity: bool,
    i420: Vec<u8>,
    scratch: Vec<u8>,
}

impl Streaming {
    fn reset(&mut self) {
        if let Some(n) = &mut self.native {
            n.flush();
        }
        self.split.reset();
        self.need_seq = true;
        self.error = false;
        self.last_time = None;
        self.discontinuity = true;
    }
}

#[repr(C)]
struct Pin {
    pin: &'static IPin_Vtbl,
    mem: &'static IMemInputPin_Vtbl,
    seek: &'static IMediaSeeking_Vtbl,
    pos: &'static PositionVtbl,
    qc: &'static IQualityControl_Vtbl,
    dec: *const Dec,
    output: bool,
    id: &'static str,
    name: &'static str,
    conn: Mutex<Conn>,
}

#[derive(Default)]
struct Conn {
    peer: Option<Com>,
    mt: Option<MediaType>,
    /// Output: the peer's IMemInputPin and the allocator. Input: the allocator the peer notified.
    input: Option<Com>,
    alloc: Option<Com>,
}

// SAFETY: the raw pointers in State/Pin are COM objects or the owning filter, used through their
// vtables from any thread as DirectShow allows.
unsafe impl Send for State {}

impl Dec {
    fn add_ref(&self) {
        // SAFETY: outer is the live controlling unknown.
        unsafe { (vt::<IUnknown_Vtbl>(self.outer).AddRef)(self.outer) };
    }
    fn release(&self) -> u32 {
        // SAFETY: as add_ref.
        unsafe { (vt::<IUnknown_Vtbl>(self.outer).Release)(self.outer) }
    }
    fn base_ptr(&self) -> *mut c_void {
        &self.base as *const _ as *mut c_void
    }
    fn state(&self) -> i32 {
        lock(&self.st).state
    }
    fn in_format(&self) -> Option<InFormat> {
        lock(&self.input.conn).mt.as_ref().and_then(in_format)
    }
}

impl Pin {
    fn d(&self) -> &Dec {
        // SAFETY: a pin lives inside its filter.
        unsafe { &*self.dec }
    }
    fn ptr(&self) -> *mut c_void {
        self as *const Pin as *mut c_void
    }
    fn types(&self) -> Vec<MediaType> {
        if self.output {
            self.d()
                .in_format()
                .map(|i| out_types(&i))
                .unwrap_or_default()
        } else {
            vec![]
        }
    }
    fn accepts(&self, m: &MediaType) -> bool {
        if self.output {
            let Some(i) = self.d().in_format() else {
                return false;
            };
            out_format(m)
                .is_some_and(|o| o.width == i.width as usize && o.height == i.height as usize)
        } else {
            in_format(m).is_some()
        }
    }
    fn clear(&self) -> Conn {
        std::mem::take(&mut *lock(&self.conn))
    }
}

unsafe fn dec_from_base<'a>(this: *mut c_void) -> &'a Dec {
    // SAFETY: `this` is the `base` field of a live Dec.
    unsafe { &*((this as *mut u8).sub(offset_of!(Dec, base)) as *const Dec) }
}

unsafe extern "system" fn inner_qi(
    this: *mut c_void,
    iid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    if iid.is_null() || out.is_null() {
        return E_POINTER;
    }
    // SAFETY: `this` is the inner unknown (the filter's first field); checked pointers.
    unsafe {
        let d = &*(this as *const Dec);
        let iid = &*iid;
        if *iid == IUnknown::IID {
            inner_add(this);
            *out = this;
            return S_OK;
        }
        if *iid == IPersist::IID || *iid == IMediaFilter::IID || *iid == IBaseFilter::IID {
            d.add_ref();
            *out = d.base_ptr();
            return S_OK;
        }
        *out = std::ptr::null_mut();
    }
    E_NOINTERFACE
}

unsafe extern "system" fn inner_add(this: *mut c_void) -> u32 {
    // SAFETY: the inner unknown of a live filter.
    unsafe { (*(this as *const Dec)).refs.fetch_add(1, Ordering::Relaxed) + 1 }
}

unsafe extern "system" fn inner_rel(this: *mut c_void) -> u32 {
    // SAFETY: as inner_add.
    let d = unsafe { &*(this as *const Dec) };
    let n = d.refs.fetch_sub(1, Ordering::Release) - 1;
    if n == 0 {
        std::sync::atomic::fence(Ordering::Acquire);
        // SAFETY: the last reference; boxed by create.
        drop(unsafe { Box::from_raw(this as *mut Dec) });
    }
    n
}

static UNK_VTBL: IUnknown_Vtbl = IUnknown_Vtbl {
    QueryInterface: inner_qi,
    AddRef: inner_add,
    Release: inner_rel,
};

/// Whether the engine's native library decodes MPEG video (else the filter is not created).
pub fn available() -> bool {
    static A: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *A.get_or_init(|| NativeDecoder::new_mpeg(false).is_some())
}

fn new_pin(output: bool, id: &'static str, name: &'static str) -> Pin {
    Pin {
        pin: if output { &OUT_PIN_VTBL } else { &IN_PIN_VTBL },
        mem: &MEM_VTBL,
        seek: &SEEK_VTBL,
        pos: &POS_VTBL,
        qc: &QC_VTBL,
        dec: std::ptr::null(),
        output,
        id,
        name,
        conn: Mutex::new(Conn::default()),
    }
}

/// Creates the decoder, aggregated by `outer` when it is not null (then `iid` must be IUnknown).
///
/// # Safety
/// `out` is writable; `outer`, when not null, is a live IUnknown that outlives the object.
pub unsafe fn create(outer: *mut c_void, iid: &GUID, out: *mut *mut c_void) -> HRESULT {
    if !outer.is_null() && *iid != IUnknown::IID {
        return CLASS_E_NOAGGREGATION;
    }
    if !available() {
        return E_FAIL;
    }
    let d = Box::into_raw(Box::new(Dec {
        unk: &UNK_VTBL,
        base: &BASE_VTBL,
        outer: std::ptr::null_mut(),
        refs: AtomicU32::new(1),
        input: new_pin(false, "In", "Input"),
        output: new_pin(true, "Out", "Output"),
        st: Mutex::new(State {
            state: STATE_STOPPED,
            clock: None,
            graph: std::ptr::null_mut(),
            name: vec![],
        }),
        control: Mutex::new(()),
        flushing: AtomicBool::new(false),
        stream: Mutex::new(Streaming {
            native: None,
            split: AuSplitter::new(),
            need_seq: true,
            error: false,
            last_time: None,
            dynamic: None,
            discontinuity: true,
            i420: vec![],
            scratch: vec![],
        }),
    }));
    // SAFETY: d is live with one (inner) reference, which the result replaces.
    unsafe {
        (*d).input.dec = d;
        (*d).output.dec = d;
        let inner = d as *mut c_void;
        (*d).outer = if outer.is_null() { inner } else { outer };
        if !outer.is_null() {
            *out = inner;
            return S_OK;
        }
        let hr = inner_qi(inner, iid, out);
        inner_rel(inner);
        hr
    }
}

// ---- IBaseFilter ----

unsafe extern "system" fn f_qi(
    this: *mut c_void,
    iid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    // SAFETY: delegates to the controlling unknown.
    unsafe {
        let d = dec_from_base(this);
        (vt::<IUnknown_Vtbl>(d.outer).QueryInterface)(d.outer, iid, out)
    }
}

unsafe extern "system" fn f_add(this: *mut c_void) -> u32 {
    // SAFETY: as f_qi.
    unsafe {
        let d = dec_from_base(this);
        (vt::<IUnknown_Vtbl>(d.outer).AddRef)(d.outer)
    }
}

unsafe extern "system" fn f_rel(this: *mut c_void) -> u32 {
    // SAFETY: as f_qi.
    unsafe { dec_from_base(this).release() }
}

unsafe extern "system" fn f_class(_: *mut c_void, clsid: *mut GUID) -> HRESULT {
    if clsid.is_null() {
        return E_POINTER;
    }
    // SAFETY: checked pointer.
    unsafe { *clsid = CLSID_CMpegVideoCodec };
    S_OK
}

fn out_alloc(d: &Dec) -> Option<Com> {
    lock(&d.output.conn).alloc.clone()
}

unsafe extern "system" fn f_stop(this: *mut c_void) -> HRESULT {
    // SAFETY: a live filter.
    let d = unsafe { dec_from_base(this) };
    let _c = lock(&d.control);
    let prev = std::mem::replace(&mut lock(&d.st).state, STATE_STOPPED);
    if prev != STATE_STOPPED {
        if let Some(a) = out_alloc(d) {
            // SAFETY: a live allocator; a waiting GetBuffer returns.
            let _ = unsafe { (a.vt::<IMemAllocator_Vtbl>().Decommit)(a.raw()) };
        }
        lock(&d.stream).reset();
    }
    S_OK
}

fn set_active(d: &Dec, state: i32) -> HRESULT {
    let _c = lock(&d.control);
    let prev = lock(&d.st).state;
    if prev == STATE_STOPPED {
        {
            let mut s = lock(&d.stream);
            if s.native.is_none() {
                s.native = NativeDecoder::new_mpeg(d.in_format().is_some_and(|i| i.mpeg2));
            }
            s.reset();
            s.dynamic = None;
        }
        d.flushing.store(false, Ordering::Release);
        if let Some(a) = out_alloc(d) {
            // SAFETY: a live allocator.
            let _ = unsafe { (a.vt::<IMemAllocator_Vtbl>().Commit)(a.raw()) };
        }
    }
    lock(&d.st).state = state;
    S_OK
}

unsafe extern "system" fn f_pause(this: *mut c_void) -> HRESULT {
    // SAFETY: a live filter.
    set_active(unsafe { dec_from_base(this) }, STATE_PAUSED)
}

unsafe extern "system" fn f_run(this: *mut c_void, _: i64) -> HRESULT {
    // SAFETY: a live filter.
    set_active(unsafe { dec_from_base(this) }, STATE_RUNNING)
}

unsafe extern "system" fn f_get_state(
    this: *mut c_void,
    _: u32,
    state: *mut FILTER_STATE,
) -> HRESULT {
    if state.is_null() {
        return E_POINTER;
    }
    // SAFETY: checked pointer.
    unsafe { *state = FILTER_STATE(dec_from_base(this).state()) };
    S_OK
}

unsafe extern "system" fn f_set_clock(this: *mut c_void, clock: *mut c_void) -> HRESULT {
    // SAFETY: clock is null or a live IReferenceClock.
    unsafe {
        let new = Com::borrow(clock);
        let old = std::mem::replace(&mut lock(&dec_from_base(this).st).clock, new);
        drop(old);
    }
    S_OK
}

unsafe extern "system" fn f_get_clock(this: *mut c_void, clock: *mut *mut c_void) -> HRESULT {
    if clock.is_null() {
        return E_POINTER;
    }
    // SAFETY: checked pointer.
    unsafe {
        *clock = lock(&dec_from_base(this).st)
            .clock
            .clone()
            .map_or(std::ptr::null_mut(), Com::into_raw);
    }
    S_OK
}

/// In, then Out.
unsafe fn pin_list(ctx: *const c_void) -> Vec<*mut c_void> {
    // SAFETY: the enumerator holds a filter reference.
    let d = unsafe { &*(ctx as *const Dec) };
    vec![d.input.ptr(), d.output.ptr()]
}

unsafe extern "system" fn f_enum_pins(this: *mut c_void, out: *mut *mut c_void) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }
    // SAFETY: checked pointer; a live filter.
    unsafe {
        let d = dec_from_base(this);
        *out = EnumPins::create(d.outer, d as *const Dec as *const c_void, pin_list, 0, 2);
        if (*out).is_null() {
            return E_OUTOFMEMORY;
        }
    }
    S_OK
}

unsafe extern "system" fn f_find_pin(
    this: *mut c_void,
    id: PCWSTR,
    out: *mut *mut c_void,
) -> HRESULT {
    if out.is_null() || id.is_null() {
        return E_POINTER;
    }
    // SAFETY: checked pointers.
    unsafe {
        let d = dec_from_base(this);
        let want = read_wstr(id.0);
        for p in [&d.input, &d.output] {
            if wide(p.id) == want {
                d.add_ref();
                *out = p.ptr();
                return S_OK;
            }
        }
        *out = std::ptr::null_mut();
    }
    VFW_E_NOT_FOUND
}

unsafe extern "system" fn f_info(this: *mut c_void, info: *mut FILTER_INFO) -> HRESULT {
    if info.is_null() {
        return E_POINTER;
    }
    // SAFETY: checked pointer; the graph pointer was given by JoinFilterGraph.
    unsafe {
        let st = lock(&dec_from_base(this).st);
        let mut name = [0u16; 128];
        copy_name(&mut name, &st.name);
        (*info).achName = name;
        let g = Com::borrow(st.graph).map_or(std::ptr::null_mut(), Com::into_raw);
        std::ptr::write(&mut (*info).pGraph as *mut _ as *mut *mut c_void, g);
    }
    S_OK
}

unsafe extern "system" fn f_join(this: *mut c_void, graph: *mut c_void, name: PCWSTR) -> HRESULT {
    // SAFETY: name is null or a NUL-terminated string.
    unsafe {
        let mut st = lock(&dec_from_base(this).st);
        st.graph = graph;
        st.name = read_wstr(name.0);
    }
    S_OK
}

unsafe extern "system" fn f_vendor(_: *mut c_void, _: *mut PWSTR) -> HRESULT {
    E_NOTIMPL
}

static BASE_VTBL: IBaseFilter_Vtbl = IBaseFilter_Vtbl {
    base__: IMediaFilter_Vtbl {
        base__: IPersist_Vtbl {
            base__: IUnknown_Vtbl {
                QueryInterface: f_qi,
                AddRef: f_add,
                Release: f_rel,
            },
            GetClassID: f_class,
        },
        Stop: f_stop,
        Pause: f_pause,
        Run: f_run,
        GetState: f_get_state,
        SetSyncSource: f_set_clock,
        GetSyncSource: f_get_clock,
    },
    EnumPins: f_enum_pins,
    FindPin: f_find_pin,
    QueryFilterInfo: f_info,
    JoinFilterGraph: f_join,
    QueryVendorInfo: f_vendor,
};

// ---------------------------------------------------------------------------------------------
// Pins (IPin)

unsafe fn pin_of<'a>(this: *mut c_void) -> &'a Pin {
    // SAFETY: `this` is a live pin's IPin face (its first field).
    unsafe { &*(this as *const Pin) }
}

unsafe extern "system" fn p_qi(
    this: *mut c_void,
    iid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    if iid.is_null() || out.is_null() {
        return E_POINTER;
    }
    // SAFETY: checked pointers; the faces are fields of the live pin.
    unsafe {
        let p = pin_of(this);
        let iid = &*iid;
        let face = if *iid == IUnknown::IID || *iid == IPin::IID {
            0
        } else if *iid == IQualityControl::IID {
            offset_of!(Pin, qc)
        } else if !p.output && *iid == IMemInputPin::IID {
            offset_of!(Pin, mem)
        } else if p.output && *iid == IMediaSeeking::IID {
            offset_of!(Pin, seek)
        } else if p.output && *iid == IID_IMEDIA_POSITION {
            offset_of!(Pin, pos)
        } else {
            *out = std::ptr::null_mut();
            return E_NOINTERFACE;
        };
        p.d().add_ref();
        *out = (this as *mut u8).add(face) as *mut c_void;
    }
    S_OK
}

unsafe extern "system" fn p_add(this: *mut c_void) -> u32 {
    // SAFETY: a live pin; outer is the live controlling unknown.
    unsafe {
        let d = pin_of(this).d();
        (vt::<IUnknown_Vtbl>(d.outer).AddRef)(d.outer)
    }
}

unsafe extern "system" fn p_rel(this: *mut c_void) -> u32 {
    // SAFETY: a live pin.
    unsafe { pin_of(this).d().release() }
}

/// One connection attempt on the output pin with a type it accepts.
fn attempt(p: &Pin, peer: &Com, m: &MediaType) -> HRESULT {
    {
        let mut c = lock(&p.conn);
        c.peer = Some(peer.clone());
        c.mt = Some(m.clone());
    }
    let mut am = AM_MEDIA_TYPE::default();
    // SAFETY: am is a local, its format block freed below; peer is a live IPin.
    unsafe {
        if mt_write(m, &mut am).is_err() {
            p.clear();
            return E_OUTOFMEMORY;
        }
        let hr = (peer.vt::<IPin_Vtbl>().ReceiveConnection)(peer.raw(), p.ptr(), &am);
        if !am.pbFormat.is_null() {
            windows::Win32::System::Com::CoTaskMemFree(Some(am.pbFormat as *const c_void));
        }
        if hr.is_err() {
            p.clear();
            return hr;
        }
        let hr = decide_allocator(p, peer, m);
        if hr.is_err() {
            let _ = (peer.vt::<IPin_Vtbl>().Disconnect)(peer.raw());
            p.clear();
            return hr;
        }
    }
    S_OK
}

/// One buffer of the picture's size (the downstream allocator when it takes those properties).
fn decide_allocator(p: &Pin, peer: &Com, m: &MediaType) -> HRESULT {
    let Some(input) = peer.qi(&IMemInputPin::IID) else {
        return VFW_E_NO_TRANSPORT;
    };
    let size = out_format(m)
        .map_or(m.sample_size as usize, |o| o.size)
        .clamp(1, 64 << 20) as i32;
    let props = ALLOCATOR_PROPERTIES {
        cBuffers: 1,
        cbBuffer: size,
        cbAlign: 1,
        cbPrefix: 0,
    };
    // SAFETY: a live IMemInputPin; out-pointers are locals.
    unsafe {
        let mi = input.vt::<IMemInputPin_Vtbl>();
        let try_alloc = |a: &Com| -> bool {
            let mut actual = ALLOCATOR_PROPERTIES::default();
            (a.vt::<IMemAllocator_Vtbl>().SetProperties)(a.raw(), &props, &mut actual).is_ok()
                && (mi.NotifyAllocator)(input.raw(), a.raw(), BOOL::from(false)).is_ok()
        };
        let mut raw = std::ptr::null_mut();
        let theirs = if (mi.GetAllocator)(input.raw(), &mut raw).is_ok() {
            Com::adopt(raw)
        } else {
            None
        };
        let chosen = match theirs {
            Some(a) if try_alloc(&a) => a,
            _ => {
                let Ok(a) = CoCreateInstance::<_, IMemAllocator>(
                    &CLSID_MemoryAllocator,
                    None::<&IUnknown>,
                    CLSCTX_INPROC_SERVER,
                ) else {
                    return E_FAIL;
                };
                let Some(ours) = Com::adopt(a.into_raw()) else {
                    return E_FAIL;
                };
                if !try_alloc(&ours) {
                    return VFW_E_NO_TRANSPORT;
                }
                ours
            }
        };
        let mut c = lock(&p.conn);
        c.input = Some(input);
        c.alloc = Some(chosen);
    }
    S_OK
}

unsafe extern "system" fn out_connect(
    this: *mut c_void,
    receive: *mut c_void,
    pmt: *const AM_MEDIA_TYPE,
) -> HRESULT {
    if receive.is_null() {
        return E_POINTER;
    }
    // SAFETY: a live pin; receive is a live IPin; pmt null or valid.
    unsafe {
        let p = pin_of(this);
        let d = p.d();
        if d.state() != STATE_STOPPED {
            return VFW_E_NOT_STOPPED;
        }
        if lock(&p.conn).peer.is_some() {
            return VFW_E_ALREADY_CONNECTED;
        }
        let Some(peer) = Com::borrow(receive) else {
            return E_POINTER;
        };
        let want = (!pmt.is_null()).then(|| mt_read(pmt));
        if let Some(w) = want.as_ref().filter(|w| !is_partial(w)) {
            if !p.accepts(w) {
                return VFW_E_TYPE_NOT_ACCEPTED;
            }
            return attempt(p, &peer, w);
        }
        let mut en = std::ptr::null_mut();
        if (peer.vt::<IPin_Vtbl>().EnumMediaTypes)(peer.raw(), &mut en).is_ok() {
            if let Some(en) = Com::adopt(en) {
                for _ in 0..1024 {
                    let mut t = std::ptr::null_mut();
                    let mut got = 0u32;
                    let hr = (en
                        .vt::<windows::Win32::Media::DirectShow::IEnumMediaTypes_Vtbl>()
                        .Next)(en.raw(), 1, &mut t, &mut got);
                    if hr != S_OK || got != 1 || t.is_null() {
                        mt_delete(t);
                        break;
                    }
                    let m = mt_read(t);
                    mt_delete(t);
                    if fits(want.as_ref(), &m) && p.accepts(&m) && attempt(p, &peer, &m).is_ok() {
                        return S_OK;
                    }
                }
            }
        }
        for m in p.types() {
            if fits(want.as_ref(), &m) && attempt(p, &peer, &m).is_ok() {
                return S_OK;
            }
        }
    }
    VFW_E_NO_ACCEPTABLE_TYPES
}

unsafe extern "system" fn in_connect(
    _: *mut c_void,
    _: *mut c_void,
    _: *const AM_MEDIA_TYPE,
) -> HRESULT {
    E_UNEXPECTED
}

unsafe extern "system" fn in_receive_connection(
    this: *mut c_void,
    connector: *mut c_void,
    pmt: *const AM_MEDIA_TYPE,
) -> HRESULT {
    if connector.is_null() || pmt.is_null() {
        return E_POINTER;
    }
    // SAFETY: a live pin; connector a live IPin; pmt a valid type.
    unsafe {
        let p = pin_of(this);
        if p.d().state() != STATE_STOPPED {
            return VFW_E_NOT_STOPPED;
        }
        if lock(&p.conn).peer.is_some() {
            return VFW_E_ALREADY_CONNECTED;
        }
        let m = mt_read(pmt);
        if !p.accepts(&m) {
            return VFW_E_TYPE_NOT_ACCEPTED;
        }
        let Some(peer) = Com::borrow(connector) else {
            return E_POINTER;
        };
        let mut c = lock(&p.conn);
        c.peer = Some(peer);
        c.mt = Some(m);
    }
    S_OK
}

unsafe extern "system" fn out_receive_connection(
    _: *mut c_void,
    _: *mut c_void,
    _: *const AM_MEDIA_TYPE,
) -> HRESULT {
    E_UNEXPECTED
}

unsafe extern "system" fn p_disconnect(this: *mut c_void) -> HRESULT {
    // SAFETY: a live pin.
    unsafe {
        let p = pin_of(this);
        if p.d().state() != STATE_STOPPED {
            return VFW_E_NOT_STOPPED;
        }
        let old = p.clear();
        if old.peer.is_none() {
            return S_FALSE;
        }
        if p.output {
            if let Some(a) = &old.alloc {
                let _ = (a.vt::<IMemAllocator_Vtbl>().Decommit)(a.raw());
            }
        }
    }
    S_OK
}

unsafe extern "system" fn p_connected_to(this: *mut c_void, out: *mut *mut c_void) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }
    // SAFETY: checked pointer; a live pin.
    unsafe {
        match lock(&pin_of(this).conn).peer.clone() {
            Some(peer) => {
                *out = peer.into_raw();
                S_OK
            }
            None => {
                *out = std::ptr::null_mut();
                VFW_E_NOT_CONNECTED
            }
        }
    }
}

unsafe extern "system" fn p_media_type(this: *mut c_void, out: *mut AM_MEDIA_TYPE) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }
    // SAFETY: checked pointer; a live pin.
    unsafe {
        match lock(&pin_of(this).conn).mt.clone() {
            Some(m) => mt_write(&m, out),
            None => {
                std::ptr::write(out, AM_MEDIA_TYPE::default());
                VFW_E_NOT_CONNECTED
            }
        }
    }
}

unsafe extern "system" fn p_info(this: *mut c_void, info: *mut PIN_INFO) -> HRESULT {
    if info.is_null() {
        return E_POINTER;
    }
    // SAFETY: checked pointer; a live pin.
    unsafe {
        let p = pin_of(this);
        let d = p.d();
        d.add_ref();
        std::ptr::write(
            &mut (*info).pFilter as *mut _ as *mut *mut c_void,
            d.base_ptr(),
        );
        (*info).dir = if p.output {
            PINDIR_OUTPUT
        } else {
            PINDIR_INPUT
        };
        let mut name = [0u16; 128];
        copy_name(&mut name, &wide(p.name));
        (*info).achName = name;
    }
    S_OK
}

unsafe extern "system" fn p_direction(this: *mut c_void, dir: *mut PIN_DIRECTION) -> HRESULT {
    if dir.is_null() {
        return E_POINTER;
    }
    // SAFETY: checked pointer.
    unsafe {
        *dir = if pin_of(this).output {
            PINDIR_OUTPUT
        } else {
            PINDIR_INPUT
        }
    };
    S_OK
}

unsafe extern "system" fn p_id(this: *mut c_void, id: *mut PWSTR) -> HRESULT {
    if id.is_null() {
        return E_POINTER;
    }
    // SAFETY: checked pointer.
    unsafe {
        let s = task_string(&wide(pin_of(this).id));
        if s.is_null() {
            return E_OUTOFMEMORY;
        }
        *id = PWSTR(s);
    }
    S_OK
}

unsafe extern "system" fn p_query_accept(this: *mut c_void, pmt: *const AM_MEDIA_TYPE) -> HRESULT {
    if pmt.is_null() {
        return E_POINTER;
    }
    // SAFETY: checked pointer; a live pin.
    unsafe {
        if pin_of(this).accepts(&mt_read(pmt)) {
            S_OK
        } else {
            S_FALSE
        }
    }
}

unsafe extern "system" fn p_enum_types(this: *mut c_void, out: *mut *mut c_void) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }
    // SAFETY: checked pointer; a live pin.
    unsafe {
        let p = pin_of(this);
        *out = EnumTypes::create(p.d().outer, p.types(), 0);
        if (*out).is_null() {
            return E_OUTOFMEMORY;
        }
    }
    S_OK
}

unsafe extern "system" fn p_internal(_: *mut c_void, _: *mut *mut c_void, _: *mut u32) -> HRESULT {
    E_NOTIMPL
}

fn out_peer(d: &Dec) -> Option<Com> {
    lock(&d.output.conn).peer.clone()
}

/// EndOfStream on the input: the rest of the stream decoded and delivered, then passed on.
unsafe extern "system" fn in_eos(this: *mut c_void) -> HRESULT {
    // SAFETY: a live pin.
    let d = unsafe { pin_of(this).d() };
    if d.flushing.load(Ordering::Acquire) {
        return S_FALSE;
    }
    {
        let mut s = lock(&d.stream);
        if let Some(au) = s.split.finish() {
            decode_au(d, &mut s, au);
        }
        if let Some(n) = &mut s.native {
            n.drain();
        }
        deliver(d, &mut s);
    }
    if let Some(peer) = out_peer(d) {
        // SAFETY: a live IPin.
        let _ = unsafe { (peer.vt::<IPin_Vtbl>().EndOfStream)(peer.raw()) };
    }
    S_OK
}

unsafe extern "system" fn in_begin_flush(this: *mut c_void) -> HRESULT {
    // SAFETY: a live pin.
    let d = unsafe { pin_of(this).d() };
    d.flushing.store(true, Ordering::Release);
    if let Some(peer) = out_peer(d) {
        // SAFETY: a live IPin; its flush releases a Receive or GetBuffer this filter waits in.
        let _ = unsafe { (peer.vt::<IPin_Vtbl>().BeginFlush)(peer.raw()) };
    }
    lock(&d.stream).reset();
    S_OK
}

unsafe extern "system" fn in_end_flush(this: *mut c_void) -> HRESULT {
    // SAFETY: a live pin.
    let d = unsafe { pin_of(this).d() };
    if let Some(peer) = out_peer(d) {
        // SAFETY: a live IPin.
        let _ = unsafe { (peer.vt::<IPin_Vtbl>().EndFlush)(peer.raw()) };
    }
    d.flushing.store(false, Ordering::Release);
    S_OK
}

unsafe extern "system" fn in_new_segment(
    this: *mut c_void,
    start: i64,
    stop: i64,
    rate: f64,
) -> HRESULT {
    // SAFETY: a live pin.
    let d = unsafe { pin_of(this).d() };
    lock(&d.stream).last_time = None;
    if let Some(peer) = out_peer(d) {
        // SAFETY: a live IPin.
        let _ = unsafe { (peer.vt::<IPin_Vtbl>().NewSegment)(peer.raw(), start, stop, rate) };
    }
    S_OK
}

unsafe extern "system" fn out_stream_call(_: *mut c_void) -> HRESULT {
    E_UNEXPECTED
}

unsafe extern "system" fn out_new_segment(_: *mut c_void, _: i64, _: i64, _: f64) -> HRESULT {
    E_UNEXPECTED
}

static IN_PIN_VTBL: IPin_Vtbl = IPin_Vtbl {
    base__: IUnknown_Vtbl {
        QueryInterface: p_qi,
        AddRef: p_add,
        Release: p_rel,
    },
    Connect: in_connect,
    ReceiveConnection: in_receive_connection,
    Disconnect: p_disconnect,
    ConnectedTo: p_connected_to,
    ConnectionMediaType: p_media_type,
    QueryPinInfo: p_info,
    QueryDirection: p_direction,
    QueryId: p_id,
    QueryAccept: p_query_accept,
    EnumMediaTypes: p_enum_types,
    QueryInternalConnections: p_internal,
    EndOfStream: in_eos,
    BeginFlush: in_begin_flush,
    EndFlush: in_end_flush,
    NewSegment: in_new_segment,
};

static OUT_PIN_VTBL: IPin_Vtbl = IPin_Vtbl {
    base__: IUnknown_Vtbl {
        QueryInterface: p_qi,
        AddRef: p_add,
        Release: p_rel,
    },
    Connect: out_connect,
    ReceiveConnection: out_receive_connection,
    Disconnect: p_disconnect,
    ConnectedTo: p_connected_to,
    ConnectionMediaType: p_media_type,
    QueryPinInfo: p_info,
    QueryDirection: p_direction,
    QueryId: p_id,
    QueryAccept: p_query_accept,
    EnumMediaTypes: p_enum_types,
    QueryInternalConnections: p_internal,
    EndOfStream: out_stream_call,
    BeginFlush: out_stream_call,
    EndFlush: out_stream_call,
    NewSegment: out_new_segment,
};

// ---------------------------------------------------------------------------------------------
// IMemInputPin (input) and the decoding

unsafe fn pin_of_mem<'a>(this: *mut c_void) -> &'a Pin {
    // SAFETY: `this` is the `mem` field of a live pin.
    unsafe { &*((this as *mut u8).sub(offset_of!(Pin, mem)) as *const Pin) }
}

unsafe extern "system" fn m_qi(
    this: *mut c_void,
    iid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    // SAFETY: delegates to the pin.
    unsafe { p_qi(pin_of_mem(this).ptr(), iid, out) }
}

unsafe extern "system" fn m_add(this: *mut c_void) -> u32 {
    // SAFETY: as m_qi.
    unsafe { p_add(pin_of_mem(this).ptr()) }
}

unsafe extern "system" fn m_rel(this: *mut c_void) -> u32 {
    // SAFETY: as m_qi.
    unsafe { p_rel(pin_of_mem(this).ptr()) }
}

unsafe extern "system" fn m_get_allocator(this: *mut c_void, out: *mut *mut c_void) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }
    // SAFETY: checked pointer; a live pin.
    unsafe {
        match lock(&pin_of_mem(this).conn).alloc.clone() {
            Some(a) => {
                *out = a.into_raw();
                S_OK
            }
            None => {
                *out = std::ptr::null_mut();
                VFW_E_NO_ALLOCATOR
            }
        }
    }
}

unsafe extern "system" fn m_notify(
    this: *mut c_void,
    alloc: *mut c_void,
    _readonly: BOOL,
) -> HRESULT {
    if alloc.is_null() {
        return E_POINTER;
    }
    // SAFETY: alloc is a live IMemAllocator.
    unsafe {
        let a = Com::borrow(alloc);
        let old = std::mem::replace(&mut lock(&pin_of_mem(this).conn).alloc, a);
        drop(old);
    }
    S_OK
}

unsafe extern "system" fn m_requirements(_: *mut c_void, _: *mut ALLOCATOR_PROPERTIES) -> HRESULT {
    E_NOTIMPL
}

/// Decodes one access unit and delivers what comes out.
fn decode_au(d: &Dec, s: &mut Streaming, mut au: mpegvideo::AccessUnit) {
    if mpegvideo::find_sequence(&au.data).is_some() {
        s.need_seq = false;
    } else if s.need_seq {
        if let Some(i) = d.in_format() {
            let mut v = i.seq;
            v.extend_from_slice(&au.data);
            au.data = v;
            s.need_seq = false;
        }
    }
    let avg = d.in_format().map_or(400_000, |i| i.avg);
    if let Some(n) = &mut s.native {
        n.push(&au.data, au.time.map(|t| (t, avg)));
    }
    deliver(d, s);
}

/// Delivers every decoded picture downstream (or drops it when that cannot be done).
fn deliver(d: &Dec, s: &mut Streaming) {
    if let Some(mut n) = s.native.take() {
        deliver_with(d, s, &mut n);
        s.native = Some(n);
    }
}

fn deliver_with(d: &Dec, s: &mut Streaming, n: &mut NativeDecoder) {
    let Some(inf) = d.in_format() else { return };
    loop {
        let Some(pk) = n.peek() else { return };
        let (pw, ph) = (
            pk.format.crop_width as usize,
            pk.format.crop_height as usize,
        );
        // the picture's own time, else one frame after the last, else the segment's start: every
        // output sample is timed (renderers schedule by it)
        let time = if pk.has_time != 0 {
            pk.time
        } else {
            s.last_time.map_or(0, |t| t.saturating_add(inf.avg))
        };
        s.last_time = Some(time);
        let time = Some(time);
        let (peer_in, alloc, mt) = {
            let c = lock(&d.output.conn);
            (c.input.clone(), c.alloc.clone(), c.mt.clone())
        };
        let (Some(peer_in), Some(alloc), Some(mt)) = (peer_in, alloc, mt) else {
            n.pop(None, 0, 0, 0, 0, 0);
            continue;
        };
        if s.error || d.flushing.load(Ordering::Acquire) || pw == 0 || ph == 0 {
            n.pop(None, 0, 0, 0, 0, 0);
            continue;
        }
        // the picture as I420
        let need = pw * ph * 3 / 2;
        s.i420.resize(need, 0);
        let st = n.pop(
            Some(&mut s.i420),
            Layout::Iyuv as u32,
            pw as u32,
            ph as u32,
            0,
            0,
        );
        if st != crate::abi::OK {
            // the native side consumed the picture only on E_BACKEND; any other failure leaves it
            // queued (E_ARGS: it could not be written): drop it so the loop moves on
            if st != crate::abi::E_BACKEND && st != crate::abi::E_NO_FRAME {
                n.pop(None, 0, 0, 0, 0, 0);
            }
            continue;
        }
        // SAFETY: a live allocator and samples it hands out; buffers bounded by GetSize.
        unsafe {
            let mut raw = std::ptr::null_mut();
            if (alloc.vt::<IMemAllocator_Vtbl>().GetBuffer)(
                alloc.raw(),
                &mut raw,
                std::ptr::null(),
                std::ptr::null(),
                0,
            )
            .is_err()
            {
                continue; // decommitted (stopping) or flushing: the picture is dropped
            }
            let Some(sample) = Com::adopt(raw) else {
                continue;
            };
            let sv = sample.vt::<IMediaSample_Vtbl>();
            // a format the downstream filter asks for with this buffer
            let mut pmt = std::ptr::null_mut();
            if (sv.GetMediaType)(sample.raw(), &mut pmt) == S_OK && !pmt.is_null() {
                let m = mt_read(pmt);
                mt_delete(pmt);
                if let Some(o) = out_format(&m) {
                    s.dynamic = Some(o);
                }
            }
            let Some(of) = s.dynamic.or_else(|| out_format(&mt)) else {
                continue;
            };
            let mut data = std::ptr::null_mut();
            if (sv.GetPointer)(sample.raw(), &mut data).is_err() || data.is_null() {
                continue;
            }
            let cap = (sv.GetSize)(sample.raw()).max(0) as usize;
            let len = of.size.min(cap);
            let (w, h) = (of.width & !1, of.height & !1);
            let stride = of.format.min_stride(of.width) as isize;
            let src = Frame {
                data: &s.i420,
                format: Format::I420,
                width: pw,
                height: ph,
                stride: pw as isize,
            };
            let opts = Options {
                dst_rect: Some((0, 0, w, h)),
                ..Options::default()
            };
            let dst_stride = if of.top_down { stride } else { -stride };
            let ok = if cap >= of.size {
                let buf = std::slice::from_raw_parts_mut(data, of.size);
                color::convert(
                    &src,
                    &mut FrameMut {
                        data: buf,
                        format: of.format,
                        width: of.width,
                        height: of.height,
                        stride: dst_stride,
                    },
                    &opts,
                )
                .is_ok()
            } else {
                // a buffer smaller than the picture gets its first bytes
                s.scratch.resize(of.size, 0);
                let r = color::convert(
                    &src,
                    &mut FrameMut {
                        data: &mut s.scratch,
                        format: of.format,
                        width: of.width,
                        height: of.height,
                        stride: dst_stride,
                    },
                    &opts,
                )
                .is_ok();
                std::ptr::copy_nonoverlapping(s.scratch.as_ptr(), data, len);
                r
            };
            if !ok {
                continue;
            }
            if (sv.SetActualDataLength)(sample.raw(), len as i32).is_err() {
                // the downstream sample refused its length: this one still goes, nothing after
                s.error = true;
            }
            if let Some(t) = time {
                let stop = t.saturating_add(inf.avg);
                let _ = (sv.SetTime)(sample.raw(), &t, &stop);
            }
            let _ = (sv.SetSyncPoint)(sample.raw(), BOOL::from(true));
            let _ = (sv.SetDiscontinuity)(sample.raw(), BOOL::from(s.discontinuity));
            s.discontinuity = false;
            let hr = (peer_in.vt::<IMemInputPin_Vtbl>().Receive)(peer_in.raw(), sample.raw());
            drop(sample);
            if hr.is_err() {
                s.error = true;
            }
        }
    }
}

unsafe fn receive_one(d: &Dec, sample: *mut c_void) -> HRESULT {
    let mut s = lock(&d.stream);
    if d.state() == STATE_STOPPED {
        return VFW_E_WRONG_STATE;
    }
    if d.flushing.load(Ordering::Acquire) {
        return S_FALSE;
    }
    if sample.is_null() {
        return E_POINTER;
    }
    // SAFETY: sample is a live IMediaSample; its data is bounded by GetSize.
    unsafe {
        let sv = vt::<IMediaSample_Vtbl>(sample);
        let mut data = std::ptr::null_mut();
        if (sv.GetPointer)(sample, &mut data).is_err() || data.is_null() {
            return S_OK;
        }
        let size = (sv.GetSize)(sample).max(0);
        let len = (sv.GetActualDataLength)(sample).clamp(0, size) as usize;
        let (mut start, mut stop) = (0i64, 0i64);
        let hr = (sv.GetTime)(sample, &mut start, &mut stop);
        let time = (hr == S_OK || hr == VFW_S_NO_STOP_TIME).then_some(start);
        let bytes = std::slice::from_raw_parts(data, len);
        let aus = s.split.push(bytes, time);
        for au in aus {
            decode_au(d, &mut s, au);
        }
    }
    S_OK
}

unsafe extern "system" fn m_receive(this: *mut c_void, sample: *mut c_void) -> HRESULT {
    // SAFETY: a live pin.
    unsafe { receive_one(pin_of_mem(this).d(), sample) }
}

unsafe extern "system" fn m_receive_multiple(
    this: *mut c_void,
    samples: *const *mut c_void,
    n: i32,
    done: *mut i32,
) -> HRESULT {
    if samples.is_null() || done.is_null() {
        return E_POINTER;
    }
    // SAFETY: samples holds n entries.
    unsafe {
        *done = 0;
        let d = pin_of_mem(this).d();
        for i in 0..n.max(0) as usize {
            let hr = receive_one(d, *samples.add(i));
            if hr != S_OK {
                return hr;
            }
            *done += 1;
        }
    }
    S_OK
}

unsafe extern "system" fn m_can_block(_: *mut c_void) -> HRESULT {
    S_OK
}

static MEM_VTBL: IMemInputPin_Vtbl = IMemInputPin_Vtbl {
    base__: IUnknown_Vtbl {
        QueryInterface: m_qi,
        AddRef: m_add,
        Release: m_rel,
    },
    GetAllocator: m_get_allocator,
    NotifyAllocator: m_notify,
    GetAllocatorRequirements: m_requirements,
    Receive: m_receive,
    ReceiveMultiple: m_receive_multiple,
    ReceiveCanBlock: m_can_block,
};

// ---------------------------------------------------------------------------------------------
// IQualityControl (both pins): accepted, not acted on

unsafe fn pin_of_qc<'a>(this: *mut c_void) -> &'a Pin {
    // SAFETY: `this` is the `qc` field of a live pin.
    unsafe { &*((this as *mut u8).sub(offset_of!(Pin, qc)) as *const Pin) }
}

unsafe extern "system" fn q_qi(
    this: *mut c_void,
    iid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    // SAFETY: delegates to the pin.
    unsafe { p_qi(pin_of_qc(this).ptr(), iid, out) }
}

unsafe extern "system" fn q_add(this: *mut c_void) -> u32 {
    // SAFETY: as q_qi.
    unsafe { p_add(pin_of_qc(this).ptr()) }
}

unsafe extern "system" fn q_rel(this: *mut c_void) -> u32 {
    // SAFETY: as q_qi.
    unsafe { p_rel(pin_of_qc(this).ptr()) }
}

unsafe extern "system" fn q_notify(_: *mut c_void, _: *mut c_void, _: Quality) -> HRESULT {
    S_OK
}

unsafe extern "system" fn q_set_sink(_: *mut c_void, _: *mut c_void) -> HRESULT {
    S_OK
}

static QC_VTBL: IQualityControl_Vtbl = IQualityControl_Vtbl {
    base__: IUnknown_Vtbl {
        QueryInterface: q_qi,
        AddRef: q_add,
        Release: q_rel,
    },
    Notify: q_notify,
    SetSink: q_set_sink,
};

// ---------------------------------------------------------------------------------------------
// IMediaSeeking and IMediaPosition on the output: passed to the upstream filter

unsafe fn pin_of_seek<'a>(this: *mut c_void) -> &'a Pin {
    // SAFETY: `this` is the `seek` field of a live pin.
    unsafe { &*((this as *mut u8).sub(offset_of!(Pin, seek)) as *const Pin) }
}

/// The upstream pin's interface `iid` (through the input's peer).
fn upstream(p: &Pin, iid: &GUID) -> Option<Com> {
    lock(&p.d().input.conn)
        .peer
        .clone()
        .and_then(|peer| peer.qi(iid))
}

macro_rules! seek_pass {
    ($name:ident, $field:ident ( $($arg:ident : $ty:ty),* )) => {
        unsafe extern "system" fn $name(this: *mut c_void $(, $arg: $ty)*) -> HRESULT {
            // SAFETY: a live pin; the upstream object is a live IMediaSeeking.
            unsafe {
                match upstream(pin_of_seek(this), &IMediaSeeking::IID) {
                    Some(u) => (u.vt::<IMediaSeeking_Vtbl>().$field)(u.raw() $(, $arg)*),
                    None => E_NOTIMPL,
                }
            }
        }
    };
}

seek_pass!(s_caps, GetCapabilities(a: *mut u32));
seek_pass!(s_check_caps, CheckCapabilities(a: *mut u32));
seek_pass!(s_format_supported, IsFormatSupported(a: *const GUID));
seek_pass!(s_preferred, QueryPreferredFormat(a: *mut GUID));
seek_pass!(s_get_format, GetTimeFormat(a: *mut GUID));
seek_pass!(s_using, IsUsingTimeFormat(a: *const GUID));
seek_pass!(s_set_format, SetTimeFormat(a: *const GUID));
seek_pass!(s_duration, GetDuration(a: *mut i64));
seek_pass!(s_stop, GetStopPosition(a: *mut i64));
seek_pass!(s_current, GetCurrentPosition(a: *mut i64));
seek_pass!(
    s_convert,
    ConvertTimeFormat(a: *mut i64, b: *const GUID, c: i64, e: *const GUID)
);
seek_pass!(
    s_set_positions,
    SetPositions(a: *mut i64, b: u32, c: *mut i64, e: u32)
);
seek_pass!(s_get_positions, GetPositions(a: *mut i64, b: *mut i64));
seek_pass!(s_available, GetAvailable(a: *mut i64, b: *mut i64));
seek_pass!(s_set_rate, SetRate(a: f64));
seek_pass!(s_get_rate, GetRate(a: *mut f64));
seek_pass!(s_preroll, GetPreroll(a: *mut i64));

unsafe extern "system" fn s_qi(
    this: *mut c_void,
    iid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    // SAFETY: delegates to the pin.
    unsafe { p_qi(pin_of_seek(this).ptr(), iid, out) }
}

unsafe extern "system" fn s_add(this: *mut c_void) -> u32 {
    // SAFETY: as s_qi.
    unsafe { p_add(pin_of_seek(this).ptr()) }
}

unsafe extern "system" fn s_rel(this: *mut c_void) -> u32 {
    // SAFETY: as s_qi.
    unsafe { p_rel(pin_of_seek(this).ptr()) }
}

static SEEK_VTBL: IMediaSeeking_Vtbl = IMediaSeeking_Vtbl {
    base__: IUnknown_Vtbl {
        QueryInterface: s_qi,
        AddRef: s_add,
        Release: s_rel,
    },
    GetCapabilities: s_caps,
    CheckCapabilities: s_check_caps,
    IsFormatSupported: s_format_supported,
    QueryPreferredFormat: s_preferred,
    GetTimeFormat: s_get_format,
    IsUsingTimeFormat: s_using,
    SetTimeFormat: s_set_format,
    GetDuration: s_duration,
    GetStopPosition: s_stop,
    GetCurrentPosition: s_current,
    ConvertTimeFormat: s_convert,
    SetPositions: s_set_positions,
    GetPositions: s_get_positions,
    GetAvailable: s_available,
    SetRate: s_set_rate,
    GetRate: s_get_rate,
    GetPreroll: s_preroll,
};

/// IID_IMediaPosition.
const IID_IMEDIA_POSITION: GUID = GUID::from_u128(0x56a868b2_0ad4_11ce_b03a_0020af0ba770);

/// IMediaPosition's vtable (IDispatch's four methods first; they answer E_NOTIMPL here).
#[repr(C)]
struct PositionVtbl {
    unk: IUnknown_Vtbl,
    get_type_info_count: unsafe extern "system" fn(*mut c_void, *mut u32) -> HRESULT,
    get_type_info: unsafe extern "system" fn(*mut c_void, u32, u32, *mut *mut c_void) -> HRESULT,
    get_ids: unsafe extern "system" fn(
        *mut c_void,
        *const GUID,
        *const *const u16,
        u32,
        u32,
        *mut i32,
    ) -> HRESULT,
    invoke: unsafe extern "system" fn(
        *mut c_void,
        i32,
        *const GUID,
        u32,
        u16,
        *mut c_void,
        *mut c_void,
        *mut c_void,
        *mut u32,
    ) -> HRESULT,
    duration: unsafe extern "system" fn(*mut c_void, *mut f64) -> HRESULT,
    set_current: unsafe extern "system" fn(*mut c_void, f64) -> HRESULT,
    current: unsafe extern "system" fn(*mut c_void, *mut f64) -> HRESULT,
    stop_time: unsafe extern "system" fn(*mut c_void, *mut f64) -> HRESULT,
    set_stop_time: unsafe extern "system" fn(*mut c_void, f64) -> HRESULT,
    preroll: unsafe extern "system" fn(*mut c_void, *mut f64) -> HRESULT,
    set_preroll: unsafe extern "system" fn(*mut c_void, f64) -> HRESULT,
    set_rate: unsafe extern "system" fn(*mut c_void, f64) -> HRESULT,
    rate: unsafe extern "system" fn(*mut c_void, *mut f64) -> HRESULT,
    can_forward: unsafe extern "system" fn(*mut c_void, *mut i32) -> HRESULT,
    can_backward: unsafe extern "system" fn(*mut c_void, *mut i32) -> HRESULT,
}

unsafe fn pin_of_pos<'a>(this: *mut c_void) -> &'a Pin {
    // SAFETY: `this` is the `pos` field of a live pin.
    unsafe { &*((this as *mut u8).sub(offset_of!(Pin, pos)) as *const Pin) }
}

macro_rules! pos_pass {
    ($name:ident, $field:ident ( $($arg:ident : $ty:ty),* )) => {
        unsafe extern "system" fn $name(this: *mut c_void $(, $arg: $ty)*) -> HRESULT {
            // SAFETY: a live pin; the upstream object is a live IMediaPosition.
            unsafe {
                match upstream(pin_of_pos(this), &IID_IMEDIA_POSITION) {
                    Some(u) => (u.vt::<PositionVtbl>().$field)(u.raw() $(, $arg)*),
                    None => E_NOTIMPL,
                }
            }
        }
    };
}

pos_pass!(mp_duration, duration(a: *mut f64));
pos_pass!(mp_set_current, set_current(a: f64));
pos_pass!(mp_current, current(a: *mut f64));
pos_pass!(mp_stop_time, stop_time(a: *mut f64));
pos_pass!(mp_set_stop_time, set_stop_time(a: f64));
pos_pass!(mp_preroll, preroll(a: *mut f64));
pos_pass!(mp_set_preroll, set_preroll(a: f64));
pos_pass!(mp_set_rate, set_rate(a: f64));
pos_pass!(mp_rate, rate(a: *mut f64));
pos_pass!(mp_can_forward, can_forward(a: *mut i32));
pos_pass!(mp_can_backward, can_backward(a: *mut i32));

unsafe extern "system" fn mp_qi(
    this: *mut c_void,
    iid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    // SAFETY: delegates to the pin.
    unsafe { p_qi(pin_of_pos(this).ptr(), iid, out) }
}

unsafe extern "system" fn mp_add(this: *mut c_void) -> u32 {
    // SAFETY: as mp_qi.
    unsafe { p_add(pin_of_pos(this).ptr()) }
}

unsafe extern "system" fn mp_rel(this: *mut c_void) -> u32 {
    // SAFETY: as mp_qi.
    unsafe { p_rel(pin_of_pos(this).ptr()) }
}

unsafe extern "system" fn mp_type_count(_: *mut c_void, n: *mut u32) -> HRESULT {
    if n.is_null() {
        return E_POINTER;
    }
    // SAFETY: checked pointer.
    unsafe { *n = 0 };
    S_OK
}

unsafe extern "system" fn mp_type_info(
    _: *mut c_void,
    _: u32,
    _: u32,
    _: *mut *mut c_void,
) -> HRESULT {
    E_NOTIMPL
}

unsafe extern "system" fn mp_ids(
    _: *mut c_void,
    _: *const GUID,
    _: *const *const u16,
    _: u32,
    _: u32,
    _: *mut i32,
) -> HRESULT {
    E_NOTIMPL
}

#[allow(clippy::too_many_arguments)]
unsafe extern "system" fn mp_invoke(
    _: *mut c_void,
    _: i32,
    _: *const GUID,
    _: u32,
    _: u16,
    _: *mut c_void,
    _: *mut c_void,
    _: *mut c_void,
    _: *mut u32,
) -> HRESULT {
    E_NOTIMPL
}

static POS_VTBL: PositionVtbl = PositionVtbl {
    unk: IUnknown_Vtbl {
        QueryInterface: mp_qi,
        AddRef: mp_add,
        Release: mp_rel,
    },
    get_type_info_count: mp_type_count,
    get_type_info: mp_type_info,
    get_ids: mp_ids,
    invoke: mp_invoke,
    duration: mp_duration,
    set_current: mp_set_current,
    current: mp_current,
    stop_time: mp_stop_time,
    set_stop_time: mp_set_stop_time,
    preroll: mp_preroll,
    set_preroll: mp_set_preroll,
    set_rate: mp_set_rate,
    rate: mp_rate,
    can_forward: mp_can_forward,
    can_backward: mp_can_backward,
};

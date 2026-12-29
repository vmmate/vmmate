//! DirectShow source splitters (the AVI splitter and the WAVE parser): the classes quartz's
//! public `CLSID_AviSplitter` / `CLSID_WAVEParser` factories create and aggregate (quartz's
//! parser.c asks for winegstreamer's `wg_avi_splitter` / `wg_wave_parser` class IDs, which
//! vmmate registers to this DLL). Written from Microsoft's DirectShow documentation (IBaseFilter,
//! IPin connection and allocator negotiation, IMediaSeeking, streaming and flushing rules);
//! Wine's quartz tests are the behavioural oracle.
//!
//! One `Filter` object: an input pin that pulls through the upstream pin's IAsyncReader (quartz's
//! File Source), and one output pin per stream with IMediaSeeking (filter-wide positions) and
//! IQualityControl. The file is parsed in this process by `crate::splitter` when the input pin
//! is connected (bounded; untrusted input). While the filter is paused or running, each connected
//! output pin has one delivery thread: NewSegment, samples from the downstream allocator filled
//! with IAsyncReader::SyncRead, EndOfStream. A seek flushes downstream and restarts the threads.
//!
//! Pins share the filter's reference count (AddRef on a pin is AddRef on the filter's controlling
//! unknown) and live until the filter is destroyed, so a stale pin pointer stays valid memory.
//! Locks: `control` serialises state changes and seeks (never taken by a delivery thread);
//! `st`, `seek` and each pin's `conn` are short-held and never held across a call into another
//! object, because downstream pins call back (ConnectedTo, GetPositions) from inside our calls.

use std::ffi::c_void;
use std::mem::offset_of;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use windows::Win32::Foundation::{
    CLASS_E_NOAGGREGATION, E_FAIL, E_INVALIDARG, E_NOINTERFACE, E_NOTIMPL, E_OUTOFMEMORY,
    E_POINTER, E_UNEXPECTED, S_FALSE, S_OK,
};
use windows::Win32::Media::DirectShow::{
    ALLOCATOR_PROPERTIES, FILTER_INFO, FILTER_STATE, IAMStreamSelect, IAMStreamSelect_Vtbl,
    IAsyncReader, IAsyncReader_Vtbl, IBaseFilter, IBaseFilter_Vtbl, IEnumMediaTypes_Vtbl,
    IMediaFilter, IMediaFilter_Vtbl, IMediaSample_Vtbl, IMediaSeeking, IMediaSeeking_Vtbl,
    IMemAllocator, IMemAllocator_Vtbl, IMemInputPin, IMemInputPin_Vtbl, IPin, IPin_Vtbl,
    IQualityControl, IQualityControl_Vtbl, PIN_DIRECTION, PIN_INFO, PINDIR_INPUT, PINDIR_OUTPUT,
    Quality, VFW_E_ALREADY_CONNECTED, VFW_E_INVALID_FILE_FORMAT, VFW_E_NO_ACCEPTABLE_TYPES,
    VFW_E_NO_TRANSPORT, VFW_E_NOT_CONNECTED, VFW_E_NOT_FOUND, VFW_E_NOT_STOPPED,
    VFW_E_TYPE_NOT_ACCEPTED,
};
use windows::Win32::Media::MediaFoundation::{
    AM_MEDIA_TYPE, CLSID_AviSplitter, CLSID_MPEG1Splitter, CLSID_MemoryAllocator, MEDIASUBTYPE_Avi,
    MEDIASUBTYPE_MPEG1Audio, MEDIASUBTYPE_MPEG1System, MEDIASUBTYPE_MPEG1Video,
    MEDIASUBTYPE_MPEG1VideoCD, MEDIASUBTYPE_WAVE, MEDIATYPE_Stream, TIME_FORMAT_MEDIA_TIME,
};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
    CoUninitialize, IPersist, IPersist_Vtbl,
};
use windows_core::{BOOL, GUID, HRESULT, IUnknown, IUnknown_Vtbl, Interface, PCWSTR, PWSTR};

use super::dsbase::{
    Com, EnumPins, EnumTypes, copy_name, fits, is_partial, lock, mt_alloc, mt_delete, mt_read,
    mt_write, read_wstr, same_type, task_string, vt, wide,
};
use crate::mp4::Source;
use crate::splitter::{self, MediaType, Parsed};

/// winegstreamer's class IDs that quartz's parser factories create (quartz/parser.c).
pub const CLSID_WG_AVI_SPLITTER: GUID = GUID::from_u128(0x272bfbfb_50d0_4078_b600_1e959c301337);
pub const CLSID_WG_WAVE_PARSER: GUID = GUID::from_u128(0x3f839ec7_5ea6_49e1_80c2_1ea300f8b0e0);
pub const CLSID_WG_MPEG1_SPLITTER: GUID = GUID::from_u128(0xa8edbf98_2442_42c5_85a1_ab05a580df53);
/// The public class IDs (what IPersist::GetClassID reports).
const CLSID_WAVE_PARSER: GUID = GUID::from_u128(0xd51bd5a1_7548_11cf_a520_0080c77ef58a);

/// The most memory the delivery allocator may hold per pin (buffers x size).
const MAX_ALLOCATOR_BYTES: i64 = 256 << 20;

const STATE_STOPPED: i32 = 0;
const STATE_PAUSED: i32 = 1;
const STATE_RUNNING: i32 = 2;

const CAPS: u32 = 0x1 | 0x2 | 0x4 | 0x10 | 0x20; // absolute, forwards, backwards, stop pos, duration

/// What one splitter class is.
pub struct Kind {
    clsid: GUID,
    /// The input pin's id and name.
    input: &'static str,
    /// The stream subtypes the input pin accepts (major type MEDIATYPE_Stream); empty: any
    /// (the decoding parser, which decides from the file's bytes).
    accepts: &'static [GUID],
    /// What the input pin enumerates (the MPEG-1 splitter lists its stream types).
    offers: &'static [GUID],
    /// Pins enumerate input first (else outputs first, as the AVI splitter's do).
    input_first: bool,
    /// The filter has IAMStreamSelect.
    stream_select: bool,
    /// One output pin per media kind, the other streams of that kind IAMStreamSelect
    /// alternatives (`splitter::pin_groups`); else one pin per stream.
    group_tracks: bool,
    parse: fn(&mut dyn Source) -> Result<Parsed, splitter::Error>,
}

pub static AVI: Kind = Kind {
    clsid: CLSID_AviSplitter,
    input: "input pin",
    accepts: &[MEDIASUBTYPE_Avi],
    offers: &[],
    input_first: false,
    stream_select: false,
    group_tracks: false,
    parse: splitter::avi,
};

pub static WAVE: Kind = Kind {
    clsid: CLSID_WAVE_PARSER,
    input: "input pin",
    accepts: &[MEDIASUBTYPE_WAVE],
    offers: &[],
    input_first: false,
    stream_select: false,
    group_tracks: false,
    parse: splitter::wave,
};

pub static MPEG1: Kind = Kind {
    clsid: CLSID_MPEG1Splitter,
    input: "Input",
    // VideoCD (CDXA RIFF) files are offered but not parsed yet
    accepts: &[
        MEDIASUBTYPE_MPEG1System,
        MEDIASUBTYPE_MPEG1Video,
        MEDIASUBTYPE_MPEG1Audio,
    ],
    offers: &[
        MEDIASUBTYPE_MPEG1System,
        MEDIASUBTYPE_MPEG1VideoCD,
        MEDIASUBTYPE_MPEG1Video,
        MEDIASUBTYPE_MPEG1Audio,
    ],
    input_first: true,
    stream_select: true,
    group_tracks: false,
    parse: splitter::mpeg,
};

/// The decoding parser (winegstreamer's `decodebin_parser`): MP4 and Matroska/WebM files whose
/// video and audio it decodes itself (com::dsdecode).
pub static DECODEBIN: Kind = Kind {
    clsid: super::dsdecode::CLSID_DECODEBIN_PARSER,
    input: "input pin",
    accepts: &[],
    offers: &[],
    input_first: false,
    stream_select: true,
    group_tracks: true,
    parse: super::dsdecode::parse,
};

// ---------------------------------------------------------------------------------------------
// The byte source: the upstream IAsyncReader

struct ReaderSource {
    reader: Com,
    size: u64,
}

impl ReaderSource {
    fn new(reader: Com) -> Option<ReaderSource> {
        let (mut total, mut avail) = (0i64, 0i64);
        // SAFETY: a live IAsyncReader; out-pointers are locals.
        let hr = unsafe {
            (reader.vt::<IAsyncReader_Vtbl>().Length)(reader.raw(), &mut total, &mut avail)
        };
        if hr.is_err() || total < 0 {
            return None;
        }
        Some(ReaderSource {
            reader,
            size: total as u64,
        })
    }
}

/// Reads `buf.len()` bytes at `offset`; false on a short read or an error.
pub(super) fn sync_read(reader: &Com, offset: u64, buf: &mut [u8]) -> bool {
    let mut done = 0usize;
    while done < buf.len() {
        let n = (buf.len() - done).min(1 << 30);
        let Some(at) = offset
            .checked_add(done as u64)
            .and_then(|o| i64::try_from(o).ok())
        else {
            return false;
        };
        // SAFETY: a live IAsyncReader; the destination holds n bytes.
        let hr = unsafe {
            (reader.vt::<IAsyncReader_Vtbl>().SyncRead)(
                reader.raw(),
                at,
                n as i32,
                buf.as_mut_ptr().add(done),
            )
        };
        if hr != S_OK {
            return false;
        }
        done += n;
    }
    true
}

impl Source for ReaderSource {
    fn size(&self) -> u64 {
        self.size
    }
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> bool {
        if offset
            .checked_add(buf.len() as u64)
            .is_none_or(|e| e > self.size)
        {
            return false;
        }
        buf.is_empty() || sync_read(&self.reader, offset, buf)
    }
}

// ---------------------------------------------------------------------------------------------
// The filter

#[repr(C)]
pub struct Filter {
    unk: &'static IUnknown_Vtbl,
    base: &'static IBaseFilter_Vtbl,
    select: &'static IAMStreamSelect_Vtbl,
    /// The controlling unknown: the aggregator, or `unk`.
    outer: *mut c_void,
    refs: AtomicU32,
    kind: &'static Kind,
    input: Box<Pin>,
    st: Mutex<State>,
    seek: Mutex<Seek>,
    /// Serialises Stop/Pause/Run and seeks (the delivery threads never take it).
    control: Mutex<()>,
}

struct State {
    state: i32,
    clock: Option<Com>,
    /// The graph (not AddRef'd: IBaseFilter::JoinFilterGraph).
    graph: *mut c_void,
    name: Vec<u16>,
    outputs: Vec<Box<Pin>>,
    /// Output pins of earlier connections, kept until the filter goes (pin pointers stay valid).
    dead: Vec<Box<Pin>>,
    reader: Option<Com>,
}

#[derive(Clone, Copy)]
pub(super) struct Seek {
    pub(super) start: i64,
    pub(super) stop: i64,
    pub(super) rate: f64,
    pub(super) duration: i64,
}

impl Filter {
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

    /// The pins in enumeration order: outputs, then the input.
    fn pins(&self) -> Vec<*const Pin> {
        let st = lock(&self.st);
        let mut v: Vec<*const Pin> = st.outputs.iter().map(|p| &**p as *const Pin).collect();
        if self.kind.input_first {
            v.insert(0, &*self.input as *const Pin);
        } else {
            v.push(&*self.input as *const Pin);
        }
        v
    }

    fn start_streaming(&self) {
        let outs: Vec<*const Pin> = lock(&self.st)
            .outputs
            .iter()
            .map(|p| &**p as *const Pin)
            .collect();
        for p in outs {
            // SAFETY: pins live as long as the filter.
            unsafe { (*p).start_worker(self) };
        }
    }

    fn stop_streaming(&self) {
        let outs: Vec<*const Pin> = lock(&self.st)
            .outputs
            .iter()
            .map(|p| &**p as *const Pin)
            .collect();
        for p in outs {
            // SAFETY: as above.
            unsafe { (*p).stop_worker() };
        }
    }

    /// The connected output pins' peers (for flushing).
    fn connected_peers(&self) -> Vec<Com> {
        let st = lock(&self.st);
        st.outputs
            .iter()
            .filter_map(|p| lock(&p.conn).peer.clone())
            .collect()
    }
}

unsafe fn filter_from_base<'a>(this: *mut c_void) -> &'a Filter {
    // SAFETY: `this` is the `base` field of a live Filter.
    unsafe { &*((this as *mut u8).sub(offset_of!(Filter, base)) as *const Filter) }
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
        let f = &*(this as *const Filter);
        let iid = &*iid;
        if *iid == IUnknown::IID {
            inner_add(this);
            *out = this;
            return S_OK;
        }
        if *iid == IPersist::IID || *iid == IMediaFilter::IID || *iid == IBaseFilter::IID {
            f.add_ref();
            *out = f.base_ptr();
            return S_OK;
        }
        if f.kind.stream_select && *iid == IAMStreamSelect::IID {
            f.add_ref();
            *out = &f.select as *const _ as *mut c_void;
            return S_OK;
        }
        *out = std::ptr::null_mut();
        E_NOINTERFACE
    }
}

unsafe extern "system" fn inner_add(this: *mut c_void) -> u32 {
    // SAFETY: the inner unknown of a live filter.
    unsafe {
        (*(this as *const Filter))
            .refs
            .fetch_add(1, Ordering::Relaxed)
            + 1
    }
}

unsafe extern "system" fn inner_rel(this: *mut c_void) -> u32 {
    // SAFETY: as inner_add.
    let f = unsafe { &*(this as *const Filter) };
    let n = f.refs.fetch_sub(1, Ordering::Release) - 1;
    if n == 0 {
        std::sync::atomic::fence(Ordering::Acquire);
        // SAFETY: the last reference.
        unsafe { destroy(this as *mut Filter) };
    }
    n
}

/// Stops delivery, drops every connection's references and frees the filter.
unsafe fn destroy(f: *mut Filter) {
    // SAFETY: the last reference: nothing else uses the filter.
    unsafe {
        let r = &*f;
        // a delivery thread cannot join itself: then the memory is left (never seen in practice)
        let me = std::thread::current().id();
        let outs: Vec<*const Pin> = lock(&r.st)
            .outputs
            .iter()
            .map(|p| &**p as *const Pin)
            .collect();
        for p in outs {
            if lock(&(*p).worker)
                .as_ref()
                .is_some_and(|w| w.handle.thread().id() == me)
            {
                return;
            }
            (*p).stop_worker();
        }
        drop(Box::from_raw(f));
    }
}

static UNK_VTBL: IUnknown_Vtbl = IUnknown_Vtbl {
    QueryInterface: inner_qi,
    AddRef: inner_add,
    Release: inner_rel,
};

/// Creates a splitter of `kind`, aggregated by `outer` when it is not null (then `iid` must be
/// IUnknown and the inner unknown is returned).
///
/// # Safety
/// `out` is writable; `outer`, when not null, is a live IUnknown that outlives the object.
pub unsafe fn create(
    kind: &'static Kind,
    outer: *mut c_void,
    iid: &GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    if !outer.is_null() && *iid != IUnknown::IID {
        return CLASS_E_NOAGGREGATION;
    }
    let input = Pin::new(std::ptr::null(), false, wide(kind.input), None, vec![]);
    let f = Box::into_raw(Box::new(Filter {
        unk: &UNK_VTBL,
        base: &BASE_VTBL,
        select: &SELECT_VTBL,
        outer: std::ptr::null_mut(),
        refs: AtomicU32::new(1),
        kind,
        input,
        st: Mutex::new(State {
            state: STATE_STOPPED,
            clock: None,
            graph: std::ptr::null_mut(),
            name: vec![],
            outputs: vec![],
            dead: vec![],
            reader: None,
        }),
        seek: Mutex::new(Seek {
            start: 0,
            stop: 0,
            rate: 1.0,
            duration: 0,
        }),
        control: Mutex::new(()),
    }));
    // SAFETY: f is live with one (inner) reference, which the result replaces.
    unsafe {
        (*f).input.filter = f;
        let inner = f as *mut c_void;
        (*f).outer = if outer.is_null() { inner } else { outer };
        if !outer.is_null() {
            *out = inner;
            return S_OK;
        }
        let hr = inner_qi(inner, iid, out);
        inner_rel(inner);
        hr
    }
}

// ---- IBaseFilter (with IMediaFilter and IPersist) ----

unsafe extern "system" fn f_qi(
    this: *mut c_void,
    iid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    // SAFETY: delegates to the controlling unknown.
    unsafe {
        let f = filter_from_base(this);
        (vt::<IUnknown_Vtbl>(f.outer).QueryInterface)(f.outer, iid, out)
    }
}

unsafe extern "system" fn f_add(this: *mut c_void) -> u32 {
    // SAFETY: as f_qi.
    unsafe {
        let f = filter_from_base(this);
        (vt::<IUnknown_Vtbl>(f.outer).AddRef)(f.outer)
    }
}

unsafe extern "system" fn f_rel(this: *mut c_void) -> u32 {
    // SAFETY: as f_qi.
    unsafe { filter_from_base(this).release() }
}

unsafe extern "system" fn f_class(this: *mut c_void, clsid: *mut GUID) -> HRESULT {
    if clsid.is_null() {
        return E_POINTER;
    }
    // SAFETY: checked pointer.
    unsafe { *clsid = filter_from_base(this).kind.clsid };
    S_OK
}

unsafe extern "system" fn f_stop(this: *mut c_void) -> HRESULT {
    // SAFETY: a live filter.
    let f = unsafe { filter_from_base(this) };
    let _c = lock(&f.control);
    let prev = std::mem::replace(&mut lock(&f.st).state, STATE_STOPPED);
    if prev != STATE_STOPPED {
        f.stop_streaming();
    }
    S_OK
}

fn set_active(f: &Filter, state: i32) -> HRESULT {
    let _c = lock(&f.control);
    let prev = std::mem::replace(&mut lock(&f.st).state, state);
    if prev == STATE_STOPPED {
        f.start_streaming();
    }
    S_OK
}

unsafe extern "system" fn f_pause(this: *mut c_void) -> HRESULT {
    // SAFETY: a live filter.
    set_active(unsafe { filter_from_base(this) }, STATE_PAUSED)
}

unsafe extern "system" fn f_run(this: *mut c_void, _start: i64) -> HRESULT {
    // SAFETY: a live filter.
    set_active(unsafe { filter_from_base(this) }, STATE_RUNNING)
}

unsafe extern "system" fn f_get_state(
    this: *mut c_void,
    _ms: u32,
    state: *mut FILTER_STATE,
) -> HRESULT {
    if state.is_null() {
        return E_POINTER;
    }
    // SAFETY: checked pointer.
    unsafe { *state = FILTER_STATE(filter_from_base(this).state()) };
    S_OK
}

unsafe extern "system" fn f_set_clock(this: *mut c_void, clock: *mut c_void) -> HRESULT {
    // SAFETY: clock is null or a live IReferenceClock.
    unsafe {
        let f = filter_from_base(this);
        let new = Com::borrow(clock);
        let old = std::mem::replace(&mut lock(&f.st).clock, new);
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
        let f = filter_from_base(this);
        *clock = lock(&f.st)
            .clock
            .clone()
            .map_or(std::ptr::null_mut(), Com::into_raw);
    }
    S_OK
}

unsafe extern "system" fn f_enum_pins(this: *mut c_void, out: *mut *mut c_void) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }
    // SAFETY: checked pointer; a live filter.
    unsafe {
        let f = filter_from_base(this);
        let count = f.pins().len();
        *out = EnumPins::create(
            f.outer,
            f as *const Filter as *const c_void,
            pin_list,
            0,
            count,
        );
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
    // SAFETY: checked pointers; pins live as long as the filter.
    unsafe {
        let f = filter_from_base(this);
        let want = read_wstr(id.0);
        for p in f.pins() {
            if (*p).name == want {
                f.add_ref();
                *out = p as *mut c_void;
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
        let f = filter_from_base(this);
        let st = lock(&f.st);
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
        let f = filter_from_base(this);
        let mut st = lock(&f.st);
        st.graph = graph;
        st.name = read_wstr(name.0);
    }
    S_OK
}

unsafe extern "system" fn f_vendor(_: *mut c_void, _: *mut PWSTR) -> HRESULT {
    E_NOTIMPL
}

/// The filter's pins for the enumerator (`ctx` is the filter).
unsafe fn pin_list(ctx: *const c_void) -> Vec<*mut c_void> {
    // SAFETY: the enumerator holds a filter reference, so ctx is a live Filter.
    unsafe {
        (*(ctx as *const Filter))
            .pins()
            .into_iter()
            .map(|p| p as *mut c_void)
            .collect()
    }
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

// ---- IAMStreamSelect: the MPEG-1 splitter (one stream per output pin, all enabled) and the
// decoding parser (one pin per media kind, its other tracks selectable) ----

unsafe fn filter_from_select<'a>(this: *mut c_void) -> &'a Filter {
    // SAFETY: `this` is the `select` field of a live Filter.
    unsafe { &*((this as *mut u8).sub(offset_of!(Filter, select)) as *const Filter) }
}

unsafe extern "system" fn ss_qi(
    this: *mut c_void,
    iid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    // SAFETY: delegates to the controlling unknown.
    unsafe {
        let f = filter_from_select(this);
        (vt::<IUnknown_Vtbl>(f.outer).QueryInterface)(f.outer, iid, out)
    }
}

unsafe extern "system" fn ss_add(this: *mut c_void) -> u32 {
    // SAFETY: as ss_qi.
    unsafe {
        let f = filter_from_select(this);
        (vt::<IUnknown_Vtbl>(f.outer).AddRef)(f.outer)
    }
}

unsafe extern "system" fn ss_rel(this: *mut c_void) -> u32 {
    // SAFETY: as ss_qi.
    unsafe { filter_from_select(this).release() }
}

/// The streams IAMStreamSelect lists, in file order: (pin, stream index). One per output pin
/// for the MPEG-1 splitter; every stream of every group for the decoding parser.
fn select_entries(f: &Filter) -> Vec<(*const Pin, usize)> {
    let st = lock(&f.st);
    let mut v: Vec<(*const Pin, usize)> = st
        .outputs
        .iter()
        .flat_map(|p| p.group.iter().map(move |&i| (&**p as *const Pin, i)))
        .collect();
    v.sort_by_key(|e| e.1);
    v
}

unsafe extern "system" fn ss_count(this: *mut c_void, n: *mut u32) -> HRESULT {
    if n.is_null() {
        return E_POINTER;
    }
    // SAFETY: checked pointer; a live filter.
    unsafe { *n = select_entries(filter_from_select(this)).len() as u32 };
    S_OK
}

#[allow(
    clippy::too_many_arguments,
    reason = "IAMStreamSelect::Info's parameters"
)]
unsafe extern "system" fn ss_info(
    this: *mut c_void,
    index: i32,
    mt: *mut *mut AM_MEDIA_TYPE,
    flags: *mut u32,
    lcid: *mut u32,
    group: *mut u32,
    name: *mut PWSTR,
    object: *mut *mut c_void,
    unk: *mut *mut c_void,
) -> HRESULT {
    // SAFETY: a live filter; every out-pointer is null-checked; the pin outlives the call (pins
    // stay allocated until the filter goes, `State::dead`).
    unsafe {
        let f = filter_from_select(this);
        let entries = select_entries(f);
        let Some(&(pin, i)) = usize::try_from(index).ok().and_then(|i| entries.get(i)) else {
            return S_FALSE;
        };
        let p = &*pin;
        let Some((parsed, _)) = &p.stream else {
            return S_FALSE;
        };
        let Some(s) = parsed.streams.get(i) else {
            return S_FALSE;
        };
        let active = p.sel.load(Ordering::Acquire) == i;
        if !mt.is_null() {
            // the active stream: the connected type; an alternative: its own first type
            let t = if active {
                lock(&p.conn).mt.clone()
            } else {
                None
            }
            .or_else(|| s.types.first().cloned());
            *mt = t.map_or(std::ptr::null_mut(), |t| mt_alloc(&t));
        }
        if !flags.is_null() {
            *flags = active as u32; // AMSTREAMSELECTINFO_ENABLED
        }
        if !lcid.is_null() {
            *lcid = splitter::lcid(&s.language);
        }
        if !group.is_null() {
            *group = if s.video { 0 } else { 1 };
        }
        if !name.is_null() {
            let label = if s.language.is_empty() {
                s.label.clone()
            } else {
                format!("{} ({})", s.label, s.language)
            };
            *name = PWSTR(task_string(&wide(&label)));
        }
        if !object.is_null() {
            f.add_ref();
            *object = p.ptr();
        }
        if !unk.is_null() {
            *unk = std::ptr::null_mut();
        }
    }
    S_OK
}

/// AMSTREAMSELECTENABLE_ENABLE, AMSTREAMSELECTENABLE_ENABLEALL.
const SELECT_ENABLE: u32 = 1;
const SELECT_ENABLE_ALL: u32 = 2;

/// Switches a pin of the decoding parser to another track of its group (a language track):
/// stopped, from the next run; paused or running, at once through the graph's IMediaSeeking (a
/// seek to the current position: the filter graph manager flushes and restarts every stream
/// with a new segment, so stream time stays right). Only a track whose decoded type is the
/// connected one is taken (the buffers fit: they are sized for the group's largest stream).
/// A pin always carries one track: disabling its active one is refused. The MPEG-1 splitter
/// (one pin per stream) does not switch (E_NOTIMPL, as Wine's). When the re-seek cannot be made
/// (no graph seeking, GetCurrentPosition failing), the switch is undone (Info keeps reporting
/// the track that plays) and the error returned. Like on Windows, Enable from inside a
/// downstream Receive on this graph's streaming thread deadlocks (the seek flushes and waits
/// for that thread); applications call it from their own threads.
unsafe extern "system" fn ss_enable(this: *mut c_void, index: i32, flags: u32) -> HRESULT {
    // SAFETY: a live filter; pins outlive the call (see ss_info).
    unsafe {
        let f = filter_from_select(this);
        if !f.kind.group_tracks {
            return E_NOTIMPL;
        }
        if flags & !(SELECT_ENABLE | SELECT_ENABLE_ALL) != 0 {
            return E_INVALIDARG;
        }
        let entries = select_entries(f);
        let Some(&(pin, i)) = usize::try_from(index).ok().and_then(|i| entries.get(i)) else {
            return E_INVALIDARG;
        };
        let p = &*pin;
        let Some((parsed, _)) = &p.stream else {
            return E_INVALIDARG;
        };
        let active = p.sel.load(Ordering::Acquire) == i;
        if flags == 0 {
            return if active { E_INVALIDARG } else { S_OK };
        }
        if active {
            return S_OK;
        }
        let (running, prev) = {
            let _c = lock(&f.control);
            let Some(stream) = parsed.streams.get(i) else {
                return E_INVALIDARG;
            };
            if let Some(mt) = &lock(&p.conn).mt
                && !stream.types.iter().any(|t| same_type(t, mt))
            {
                return VFW_E_TYPE_NOT_ACCEPTED;
            }
            (f.state() != STATE_STOPPED, p.sel.swap(i, Ordering::AcqRel))
        };
        if !running {
            return S_OK;
        }
        let graph = lock(&f.st).graph;
        // the graph (not AddRef'd by the filter) outlives its filters; our lock is not held,
        // so its SetPositions may call back into this filter's pins
        let hr = match (!graph.is_null())
            .then(|| Com::borrow(graph).and_then(|g| g.qi(&IMediaSeeking::IID)))
            .flatten()
        {
            Some(g) => {
                let gs = g.vt::<IMediaSeeking_Vtbl>();
                let mut cur = 0i64;
                match (gs.GetCurrentPosition)(g.raw(), &mut cur).ok() {
                    // AM_SEEKING_AbsolutePositioning; the stop position stays
                    Ok(()) => (gs.SetPositions)(g.raw(), &mut cur, 1, std::ptr::null_mut(), 0),
                    Err(e) => e.code(),
                }
            }
            None => E_FAIL,
        };
        if hr.is_err() {
            // undo unless another Enable has switched the pin since
            let _ = p
                .sel
                .compare_exchange(i, prev, Ordering::AcqRel, Ordering::Acquire);
            return hr;
        }
        S_OK
    }
}

static SELECT_VTBL: IAMStreamSelect_Vtbl = IAMStreamSelect_Vtbl {
    base__: IUnknown_Vtbl {
        QueryInterface: ss_qi,
        AddRef: ss_add,
        Release: ss_rel,
    },
    Count: ss_count,
    Info: ss_info,
    Enable: ss_enable,
};

// ---------------------------------------------------------------------------------------------
// Pins

#[repr(C)]
struct Pin {
    pin: &'static IPin_Vtbl,
    seeking: &'static IMediaSeeking_Vtbl,
    qc: &'static IQualityControl_Vtbl,
    filter: *const Filter,
    output: bool,
    name: Vec<u16>,
    /// Output pins: the parsed file and this pin's first stream in it.
    stream: Option<(Arc<Parsed>, usize)>,
    /// The streams this pin can carry (its first, then IAMStreamSelect alternatives).
    group: Vec<usize>,
    /// The stream it carries now (one of `group`; set by IAMStreamSelect::Enable, read when
    /// delivery starts).
    sel: AtomicUsize,
    conn: Mutex<Conn>,
    worker: Mutex<Option<Worker>>,
}

#[derive(Default)]
struct Conn {
    peer: Option<Com>,
    mt: Option<MediaType>,
    /// Output pins: the peer's IMemInputPin and the negotiated allocator.
    input: Option<Com>,
    alloc: Option<Com>,
}

struct Worker {
    quit: Arc<AtomicBool>,
    handle: JoinHandle<()>,
}

impl Pin {
    fn new(
        filter: *const Filter,
        output: bool,
        name: Vec<u16>,
        stream: Option<(Arc<Parsed>, usize)>,
        group: Vec<usize>,
    ) -> Box<Pin> {
        let first = stream.as_ref().map_or(0, |s| s.1);
        Box::new(Pin {
            pin: &PIN_VTBL,
            seeking: &SEEK_VTBL,
            qc: &QC_VTBL,
            filter,
            output,
            name,
            stream,
            group,
            sel: AtomicUsize::new(first),
            conn: Mutex::new(Conn::default()),
            worker: Mutex::new(None),
        })
    }

    fn f(&self) -> &Filter {
        // SAFETY: a pin never outlives its filter.
        unsafe { &*self.filter }
    }

    fn ptr(&self) -> *mut c_void {
        self as *const Pin as *mut c_void
    }

    /// The parsed file and the stream this output pin carries now.
    fn current(&self) -> Option<(Arc<Parsed>, usize)> {
        let (p, _) = self.stream.as_ref()?;
        let i = self.sel.load(Ordering::Acquire);
        (i < p.streams.len()).then(|| (p.clone(), i))
    }

    fn types(&self) -> Vec<MediaType> {
        match self.current() {
            Some((p, i)) => p.streams[i].types.clone(),
            // the input pin lists the stream types it parses (MPEG-1 splitter)
            None => self
                .f()
                .kind
                .offers
                .iter()
                .map(|g| MediaType {
                    major: MEDIATYPE_Stream.to_u128(),
                    sub: g.to_u128(),
                    fixed: true,
                    temporal: true,
                    sample_size: 1,
                    format_type: 0,
                    format: vec![],
                })
                .collect(),
        }
    }

    fn accepts(&self, m: &MediaType) -> bool {
        if self.output {
            self.types().iter().any(|t| same_type(t, m))
        } else {
            m.major == MEDIATYPE_Stream.to_u128()
                && (self.f().kind.accepts.is_empty()
                    || self.f().kind.accepts.iter().any(|g| g.to_u128() == m.sub))
        }
    }

    /// Starts this output pin's delivery thread when it is connected (allocator committed).
    fn start_worker(&self, f: &Filter) {
        let (peer, input, alloc, mt) = {
            let c = lock(&self.conn);
            match (&c.peer, &c.input, &c.alloc, &c.mt) {
                (Some(p), Some(i), Some(a), Some(m)) => {
                    (p.clone(), i.clone(), a.clone(), m.clone())
                }
                _ => return,
            }
        };
        let Some(reader) = lock(&f.st).reader.clone() else {
            return;
        };
        let Some((parsed, index)) = self.current() else {
            return;
        };
        // SAFETY: a live allocator.
        if unsafe { (alloc.vt::<IMemAllocator_Vtbl>().Commit)(alloc.raw()) }.is_err() {
            return;
        }
        let seek = *lock(&f.seek);
        let quit = Arc::new(AtomicBool::new(false));
        let q = quit.clone();
        let seek_of = SendPtr(&f.seek as *const Mutex<Seek>);
        let handle = std::thread::Builder::new()
            .name("vmmate dshow splitter".into())
            .spawn(move || {
                let seek_of = seek_of;
                // DirectShow streaming threads are COM threads (the multithreaded apartment)
                // SAFETY: paired with CoUninitialize when it succeeded.
                let com = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok();
                let stream = &parsed.streams[index];
                if stream.decode.is_some() {
                    super::dsdecode::deliver(
                        stream, &mt, &reader, &peer, &input, &alloc, seek, seek_of.0, &q,
                    );
                } else {
                    deliver(stream, &reader, &peer, &input, &alloc, seek, seek_of.0, &q);
                }
                drop((reader, peer, input, alloc));
                if com {
                    // SAFETY: this thread's successful CoInitializeEx.
                    unsafe { CoUninitialize() };
                }
            });
        match handle {
            Ok(handle) => *lock(&self.worker) = Some(Worker { quit, handle }),
            // no thread: give the allocator's buffers back now (stop_worker has nothing to stop)
            Err(_) => {
                if let Some(a) = lock(&self.conn).alloc.clone() {
                    // SAFETY: a live allocator.
                    let _ = unsafe { (a.vt::<IMemAllocator_Vtbl>().Decommit)(a.raw()) };
                }
            }
        }
    }

    /// Stops this pin's delivery thread (its allocator decommitted so a waiting GetBuffer returns).
    fn stop_worker(&self) {
        let Some(w) = lock(&self.worker).take() else {
            return;
        };
        w.quit.store(true, Ordering::Release);
        if let Some(a) = lock(&self.conn).alloc.clone() {
            // SAFETY: a live allocator.
            unsafe {
                let _ = (a.vt::<IMemAllocator_Vtbl>().Decommit)(a.raw());
            }
        }
        if w.handle.thread().id() != std::thread::current().id() {
            let _ = w.handle.join();
        }
    }

    /// Drops this pin's connection (and, for outputs, the allocator).
    fn clear(&self) -> Conn {
        std::mem::take(&mut *lock(&self.conn))
    }
}

struct SendPtr<T>(*const T);
// SAFETY: the pointee (the filter's seek state) outlives every delivery thread: threads are
// joined before the filter is freed.
unsafe impl<T> Send for SendPtr<T> {}

/// One output pin's delivery: NewSegment, the stream's samples from the segment start, then
/// EndOfStream; stops early (without EndOfStream) when told to quit, when no buffer can be had
/// (the allocator was decommitted or the peer is flushing) or when the peer refuses a sample.
#[allow(clippy::too_many_arguments)]
fn deliver(
    stream: &splitter::Stream,
    reader: &Com,
    peer: &Com,
    input: &Com,
    alloc: &Com,
    seek: Seek,
    seek_of: *const Mutex<Seek>,
    quit: &AtomicBool,
) {
    let rate = if seek.rate > 0.0 { seek.rate } else { 1.0 };
    let rel = |t: i64| -> i64 { ((t.saturating_sub(seek.start)) as f64 / rate) as i64 };
    // SAFETY: live peer objects (references held by this thread).
    unsafe {
        let pin = peer.vt::<IPin_Vtbl>();
        if (pin.NewSegment)(peer.raw(), seek.start, seek.stop, rate).is_err() {
            return;
        }
        let mut first = true;
        let mut end = true;
        for p in &stream.packets[stream.first_packet(seek.start)..] {
            if quit.load(Ordering::Acquire) {
                return;
            }
            // the stop position may move while playing (SetPositions without a new start)
            let stop = (*seek_of).lock().map(|s| s.stop).unwrap_or(seek.stop);
            if p.start >= stop {
                break;
            }
            let mut raw = std::ptr::null_mut();
            let a = alloc.vt::<IMemAllocator_Vtbl>();
            if (a.GetBuffer)(alloc.raw(), &mut raw, std::ptr::null(), std::ptr::null(), 0).is_err()
            {
                return;
            }
            let Some(sample) = Com::adopt(raw) else {
                return;
            };
            let s = sample.vt::<IMediaSample_Vtbl>();
            let mut data = std::ptr::null_mut();
            if (s.GetPointer)(sample.raw(), &mut data).is_err() || data.is_null() {
                return;
            }
            let cap = (s.GetSize)(sample.raw()).max(0) as u32;
            let n = p.size.min(cap);
            let buf = std::slice::from_raw_parts_mut(data, n as usize);
            if !sync_read(reader, p.offset, buf) {
                break; // the file shrank or the reader failed: end the stream here
            }
            let _ = (s.SetActualDataLength)(sample.raw(), n as i32);
            if p.timed || first {
                let (t0, t1) = (rel(p.start), rel(p.stop));
                let _ = (s.SetTime)(sample.raw(), &t0, &t1);
            }
            let _ = (s.SetSyncPoint)(sample.raw(), BOOL::from(p.sync));
            let _ = (s.SetDiscontinuity)(sample.raw(), BOOL::from(first));
            let _ = (s.SetPreroll)(sample.raw(), BOOL::from(p.stop <= seek.start));
            first = false;
            let hr = (input.vt::<IMemInputPin_Vtbl>().Receive)(input.raw(), sample.raw());
            drop(sample);
            if hr == S_FALSE {
                break;
            }
            if hr.is_err() {
                end = false;
                break;
            }
        }
        if end && !quit.load(Ordering::Acquire) {
            let _ = (pin.EndOfStream)(peer.raw());
        }
    }
}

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
        let base = this as *mut u8;
        let face = if *iid == IUnknown::IID || *iid == IPin::IID {
            0
        } else if p.output && *iid == IMediaSeeking::IID {
            offset_of!(Pin, seeking)
        } else if p.output && *iid == IQualityControl::IID {
            offset_of!(Pin, qc)
        } else {
            *out = std::ptr::null_mut();
            return E_NOINTERFACE;
        };
        p.f().add_ref();
        *out = base.add(face) as *mut c_void;
    }
    S_OK
}

unsafe extern "system" fn p_add(this: *mut c_void) -> u32 {
    // SAFETY: a live pin.
    let f = unsafe { pin_of(this).f() };
    // SAFETY: outer is the live controlling unknown.
    unsafe { (vt::<IUnknown_Vtbl>(f.outer).AddRef)(f.outer) }
}

unsafe extern "system" fn p_rel(this: *mut c_void) -> u32 {
    // SAFETY: a live pin.
    unsafe { pin_of(this).f().release() }
}

/// Tries one connection type with `peer` (the type already passed QueryAccept).
fn attempt(p: &Pin, peer: &Com, m: &MediaType) -> HRESULT {
    {
        let mut c = lock(&p.conn);
        c.peer = Some(peer.clone());
        c.mt = Some(m.clone());
    }
    let mut am = AM_MEDIA_TYPE::default();
    // SAFETY: am is a local; freed below.
    unsafe {
        if mt_write(m, &mut am).is_err() {
            p.clear();
            return E_OUTOFMEMORY;
        }
        let hr = (peer.vt::<IPin_Vtbl>().ReceiveConnection)(peer.raw(), p.ptr(), &am);
        if !am.pbFormat.is_null() {
            CoTaskMemFree(Some(am.pbFormat as *const c_void));
        }
        if hr.is_err() {
            p.clear();
            return hr;
        }
        let hr = decide_allocator(p, peer);
        if hr.is_err() {
            let _ = (peer.vt::<IPin_Vtbl>().Disconnect)(peer.raw());
            p.clear();
            return hr;
        }
    }
    S_OK
}

/// Allocator negotiation for an output pin: the peer's allocator when it takes our properties,
/// else a memory allocator of our own.
fn decide_allocator(p: &Pin, peer: &Com) -> HRESULT {
    let Some(input) = peer.qi(&IMemInputPin::IID) else {
        return VFW_E_NO_TRANSPORT;
    };
    let Some((parsed, index)) = p.current() else {
        return E_UNEXPECTED;
    };
    let s = &parsed.streams[index];
    // buffers for the largest stream of the pin's group: an alternative switched to later fits
    let max_size = p
        .group
        .iter()
        .filter_map(|&i| parsed.streams.get(i))
        .map(|s| s.max_size)
        .max()
        .unwrap_or(s.max_size);
    let mut req = ALLOCATOR_PROPERTIES::default();
    // SAFETY: a live IMemInputPin; out-pointers are locals.
    unsafe {
        let mi = input.vt::<IMemInputPin_Vtbl>();
        let _ = (mi.GetAllocatorRequirements)(input.raw(), &mut req);
        let size = (max_size.min(i32::MAX as u32) as i32)
            .max(req.cbBuffer)
            .max(1);
        let want = if s.video { 4 } else { 8 };
        let count = want
            .max(req.cBuffers)
            .min((MAX_ALLOCATOR_BYTES / size as i64).max(1) as i32)
            .max(1);
        let props = ALLOCATOR_PROPERTIES {
            cBuffers: count,
            cbBuffer: size,
            cbAlign: req.cbAlign.max(1),
            cbPrefix: req.cbPrefix.max(0),
        };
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

unsafe extern "system" fn p_connect(
    this: *mut c_void,
    receive: *mut c_void,
    pmt: *const AM_MEDIA_TYPE,
) -> HRESULT {
    if receive.is_null() {
        return E_POINTER;
    }
    // SAFETY: a live pin; receive is a live IPin; pmt is null or a valid type.
    unsafe {
        let p = pin_of(this);
        if !p.output {
            return E_UNEXPECTED;
        }
        let f = p.f();
        if f.state() != STATE_STOPPED {
            return VFW_E_NOT_STOPPED;
        }
        if lock(&p.conn).peer.is_some() {
            return VFW_E_ALREADY_CONNECTED;
        }
        let live = lock(&f.st).outputs.iter().any(|o| std::ptr::eq(&**o, p));
        if !live {
            return E_UNEXPECTED;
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
        // the receiving pin's preferred types first, then ours
        let mut en = std::ptr::null_mut();
        if (peer.vt::<IPin_Vtbl>().EnumMediaTypes)(peer.raw(), &mut en).is_ok() {
            if let Some(en) = Com::adopt(en) {
                for _ in 0..1024 {
                    let mut t = std::ptr::null_mut();
                    let mut got = 0u32;
                    let hr = (en.vt::<IEnumMediaTypes_Vtbl>().Next)(en.raw(), 1, &mut t, &mut got);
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

unsafe extern "system" fn p_receive_connection(
    this: *mut c_void,
    connector: *mut c_void,
    pmt: *const AM_MEDIA_TYPE,
) -> HRESULT {
    if connector.is_null() || pmt.is_null() {
        return E_POINTER;
    }
    // SAFETY: a live pin; connector is a live IPin; pmt is a valid type.
    unsafe {
        let p = pin_of(this);
        if p.output {
            return E_UNEXPECTED;
        }
        let f = p.f();
        if f.state() != STATE_STOPPED {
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
        let Some(reader) = peer.qi(&IAsyncReader::IID) else {
            return VFW_E_NO_TRANSPORT;
        };
        let Some(mut src) = ReaderSource::new(reader.clone()) else {
            return E_FAIL;
        };
        let parsed = match (f.kind.parse)(&mut src) {
            Ok(p) => Arc::new(p),
            Err(splitter::Error::Io) => return E_FAIL,
            Err(splitter::Error::Invalid(_)) => return VFW_E_INVALID_FILE_FORMAT,
        };
        let groups: Vec<Vec<usize>> = if f.kind.group_tracks {
            splitter::pin_groups(&parsed)
        } else {
            (0..parsed.streams.len()).map(|i| vec![i]).collect()
        };
        let outputs: Vec<Box<Pin>> = groups
            .into_iter()
            .map(|g| {
                let i = g[0];
                Pin::new(
                    f,
                    true,
                    wide(&parsed.streams[i].name),
                    Some((parsed.clone(), i)),
                    g,
                )
            })
            .collect();
        {
            let mut s = lock(&f.seek);
            *s = Seek {
                start: 0,
                stop: parsed.duration,
                rate: 1.0,
                duration: parsed.duration,
            };
        }
        {
            let mut st = lock(&f.st);
            let old = std::mem::replace(&mut st.outputs, outputs);
            st.dead.extend(old);
            st.reader = Some(reader);
        }
        let mut c = lock(&p.conn);
        c.peer = Some(peer);
        c.mt = Some(m);
    }
    S_OK
}

unsafe extern "system" fn p_disconnect(this: *mut c_void) -> HRESULT {
    // SAFETY: a live pin.
    unsafe {
        let p = pin_of(this);
        let f = p.f();
        if f.state() != STATE_STOPPED {
            return VFW_E_NOT_STOPPED;
        }
        let old = p.clear();
        if old.peer.is_none() {
            return S_FALSE;
        }
        if let Some(a) = &old.alloc {
            let _ = (a.vt::<IMemAllocator_Vtbl>().Decommit)(a.raw());
        }
        drop(old);
        if !p.output {
            // the input goes: so do the output pins (their peers disconnected first)
            let outs = {
                let mut st = lock(&f.st);
                st.reader = None;
                std::mem::take(&mut st.outputs)
            };
            for o in &outs {
                let peer = lock(&o.conn).peer.clone();
                if let Some(peer) = peer {
                    let _ = (peer.vt::<IPin_Vtbl>().Disconnect)(peer.raw());
                }
                o.clear();
            }
            lock(&f.st).dead.extend(outs);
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
        let peer = lock(&pin_of(this).conn).peer.clone();
        match peer {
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
        let mt = lock(&pin_of(this).conn).mt.clone();
        match mt {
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
        let f = p.f();
        f.add_ref();
        std::ptr::write(
            &mut (*info).pFilter as *mut _ as *mut *mut c_void,
            f.base_ptr(),
        );
        (*info).dir = if p.output {
            PINDIR_OUTPUT
        } else {
            PINDIR_INPUT
        };
        let mut name = [0u16; 128];
        copy_name(&mut name, &p.name);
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
        let s = task_string(&pin_of(this).name);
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
        *out = EnumTypes::create(p.f().outer, p.types(), 0);
        if (*out).is_null() {
            return E_OUTOFMEMORY;
        }
    }
    S_OK
}

unsafe extern "system" fn p_internal(_: *mut c_void, _: *mut *mut c_void, _: *mut u32) -> HRESULT {
    E_NOTIMPL
}

/// EndOfStream, BeginFlush, EndFlush: only an input pin of a push filter gets them.
unsafe extern "system" fn p_stream_call(this: *mut c_void) -> HRESULT {
    // SAFETY: a live pin.
    if unsafe { pin_of(this).output } {
        E_UNEXPECTED
    } else {
        S_OK
    }
}

unsafe extern "system" fn p_new_segment(this: *mut c_void, _: i64, _: i64, _: f64) -> HRESULT {
    // SAFETY: a live pin.
    if unsafe { pin_of(this).output } {
        E_UNEXPECTED
    } else {
        S_OK
    }
}

static PIN_VTBL: IPin_Vtbl = IPin_Vtbl {
    base__: IUnknown_Vtbl {
        QueryInterface: p_qi,
        AddRef: p_add,
        Release: p_rel,
    },
    Connect: p_connect,
    ReceiveConnection: p_receive_connection,
    Disconnect: p_disconnect,
    ConnectedTo: p_connected_to,
    ConnectionMediaType: p_media_type,
    QueryPinInfo: p_info,
    QueryDirection: p_direction,
    QueryId: p_id,
    QueryAccept: p_query_accept,
    EnumMediaTypes: p_enum_types,
    QueryInternalConnections: p_internal,
    EndOfStream: p_stream_call,
    BeginFlush: p_stream_call,
    EndFlush: p_stream_call,
    NewSegment: p_new_segment,
};

// ---- IMediaSeeking (output pins; positions are the filter's) ----

unsafe fn pin_of_seek<'a>(this: *mut c_void) -> &'a Pin {
    // SAFETY: `this` is the `seeking` field of a live pin.
    unsafe { &*((this as *mut u8).sub(offset_of!(Pin, seeking)) as *const Pin) }
}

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

unsafe extern "system" fn s_caps(_: *mut c_void, caps: *mut u32) -> HRESULT {
    if caps.is_null() {
        return E_POINTER;
    }
    // SAFETY: checked pointer.
    unsafe { *caps = CAPS };
    S_OK
}

unsafe extern "system" fn s_check_caps(_: *mut c_void, caps: *mut u32) -> HRESULT {
    if caps.is_null() {
        return E_POINTER;
    }
    // SAFETY: checked pointer.
    unsafe {
        let want = *caps;
        let have = want & CAPS;
        *caps = have;
        if have == 0 {
            E_FAIL
        } else if have != want {
            S_FALSE
        } else {
            S_OK
        }
    }
}

fn is_media_time(g: *const GUID) -> bool {
    // SAFETY: g is null or a valid GUID.
    g.is_null() || unsafe { *g == TIME_FORMAT_MEDIA_TIME }
}

unsafe extern "system" fn s_format_supported(_: *mut c_void, g: *const GUID) -> HRESULT {
    if g.is_null() {
        return E_POINTER;
    }
    if is_media_time(g) { S_OK } else { S_FALSE }
}

unsafe extern "system" fn s_get_format(_: *mut c_void, g: *mut GUID) -> HRESULT {
    if g.is_null() {
        return E_POINTER;
    }
    // SAFETY: checked pointer.
    unsafe { *g = TIME_FORMAT_MEDIA_TIME };
    S_OK
}

unsafe extern "system" fn s_set_format(_: *mut c_void, g: *const GUID) -> HRESULT {
    if g.is_null() {
        return E_POINTER;
    }
    if is_media_time(g) { S_OK } else { E_INVALIDARG }
}

fn with_seek<R>(this: *mut c_void, f: impl FnOnce(&mut Seek) -> R) -> R {
    // SAFETY: a live pin's seeking face.
    let p = unsafe { pin_of_seek(this) };
    let mut s = lock(&p.f().seek);
    f(&mut s)
}

unsafe extern "system" fn s_duration(this: *mut c_void, d: *mut i64) -> HRESULT {
    if d.is_null() {
        return E_POINTER;
    }
    // SAFETY: checked pointer.
    with_seek(this, |s| unsafe { *d = s.duration });
    S_OK
}

unsafe extern "system" fn s_stop_pos(this: *mut c_void, t: *mut i64) -> HRESULT {
    if t.is_null() {
        return E_POINTER;
    }
    // SAFETY: checked pointer.
    with_seek(this, |s| unsafe { *t = s.stop });
    S_OK
}

unsafe extern "system" fn s_current(this: *mut c_void, t: *mut i64) -> HRESULT {
    if t.is_null() {
        return E_POINTER;
    }
    // SAFETY: checked pointer.
    with_seek(this, |s| unsafe { *t = s.start });
    S_OK
}

unsafe extern "system" fn s_convert(
    _: *mut c_void,
    target: *mut i64,
    tf: *const GUID,
    source: i64,
    sf: *const GUID,
) -> HRESULT {
    if target.is_null() {
        return E_POINTER;
    }
    if !is_media_time(tf) || !is_media_time(sf) {
        return E_INVALIDARG;
    }
    // SAFETY: checked pointer.
    unsafe { *target = source };
    S_OK
}

unsafe extern "system" fn s_set_positions(
    this: *mut c_void,
    cur: *mut i64,
    cflags: u32,
    stop: *mut i64,
    sflags: u32,
) -> HRESULT {
    let (cmode, smode) = (cflags & 3, sflags & 3);
    if (cmode != 0 && cur.is_null()) || (smode != 0 && stop.is_null()) {
        return E_POINTER;
    }
    // SAFETY: a live pin; checked pointers.
    unsafe {
        let p = pin_of_seek(this);
        let f = p.f();
        let _c = lock(&f.control);
        let restart = {
            let mut s = lock(&f.seek);
            let old_start = s.start;
            match cmode {
                1 => s.start = *cur,
                2 | 3 => s.start = s.start.saturating_add(*cur),
                _ => {}
            }
            match smode {
                1 => s.stop = *stop,
                2 => s.stop = s.stop.saturating_add(*stop),
                3 => s.stop = s.start.saturating_add(*stop),
                _ => {}
            }
            if cflags & 8 != 0 && !cur.is_null() {
                *cur = s.start;
            }
            if sflags & 8 != 0 && !stop.is_null() {
                *stop = s.stop;
            }
            cmode != 0 && (s.start != old_start || cmode == 1)
        };
        if restart && f.state() != STATE_STOPPED {
            let peers = f.connected_peers();
            for peer in &peers {
                let _ = (peer.vt::<IPin_Vtbl>().BeginFlush)(peer.raw());
            }
            f.stop_streaming();
            for peer in &peers {
                let _ = (peer.vt::<IPin_Vtbl>().EndFlush)(peer.raw());
            }
            f.start_streaming();
        }
    }
    S_OK
}

unsafe extern "system" fn s_get_positions(
    this: *mut c_void,
    cur: *mut i64,
    stop: *mut i64,
) -> HRESULT {
    // SAFETY: null-checked pointers.
    with_seek(this, |s| unsafe {
        if !cur.is_null() {
            *cur = s.start;
        }
        if !stop.is_null() {
            *stop = s.stop;
        }
    });
    S_OK
}

unsafe extern "system" fn s_available(
    this: *mut c_void,
    earliest: *mut i64,
    latest: *mut i64,
) -> HRESULT {
    // SAFETY: null-checked pointers.
    with_seek(this, |s| unsafe {
        if !earliest.is_null() {
            *earliest = 0;
        }
        if !latest.is_null() {
            *latest = s.duration;
        }
    });
    S_OK
}

unsafe extern "system" fn s_set_rate(this: *mut c_void, rate: f64) -> HRESULT {
    if !(rate > 0.0) || !rate.is_finite() {
        return E_INVALIDARG;
    }
    with_seek(this, |s| s.rate = rate);
    S_OK
}

unsafe extern "system" fn s_get_rate(this: *mut c_void, rate: *mut f64) -> HRESULT {
    if rate.is_null() {
        return E_POINTER;
    }
    // SAFETY: checked pointer.
    with_seek(this, |s| unsafe { *rate = s.rate });
    S_OK
}

unsafe extern "system" fn s_preroll(_: *mut c_void, _: *mut i64) -> HRESULT {
    E_NOTIMPL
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
    QueryPreferredFormat: s_get_format,
    GetTimeFormat: s_get_format,
    IsUsingTimeFormat: s_format_supported,
    SetTimeFormat: s_set_format,
    GetDuration: s_duration,
    GetStopPosition: s_stop_pos,
    GetCurrentPosition: s_current,
    ConvertTimeFormat: s_convert,
    SetPositions: s_set_positions,
    GetPositions: s_get_positions,
    GetAvailable: s_available,
    SetRate: s_set_rate,
    GetRate: s_get_rate,
    GetPreroll: s_preroll,
};

// ---- IQualityControl (output pins: accepted, not acted on) ----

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

//! The library's face to Wine: `__wine_unix_call_funcs` and `__wine_unix_call_wow64_funcs`, the
//! tables ntdll.so hands mmdevapi.dll (64-bit and 32-bit callers) for winecoreaudio.drv.
//!
//! Per-call fallback: Wine's own driver sits beside this library as winecoreaudio_wine.so. With
//! VMMATE_AUDIO=1 render streams are ours (create_stream for eRender, is_format_supported for
//! eRender, and every stream call on a handle of ours); everything else (endpoint lists and their
//! microphone gating, mix format, device period, properties, capture, MIDI, aux) goes to Wine's.
//! Without it every call goes to Wine's: the library is then a pass-through.

use crate::abi::*;
use crate::host::{self, CreateArgs, log};
use crate::sys::*;
use std::ffi::c_void;
use std::sync::OnceLock;

pub type Entry = unsafe extern "C" fn(*mut c_void) -> u32;

struct Wine {
    f64: &'static [Entry; func::COUNT],
    f32: Option<&'static [Entry; func::COUNT]>,
}

fn wine() -> Option<&'static Wine> {
    static W: OnceLock<Option<Wine>> = OnceLock::new();
    W.get_or_init(|| {
        let dir = own_dir()?;
        let path =
            std::env::var("VMMATE_AUDIO_WINE_SO").unwrap_or(format!("{dir}/winecoreaudio_wine.so"));
        let h = dl_open(&path, RTLD_NOW | RTLD_LOCAL);
        if h.is_null() {
            eprintln!("vmmate-audio: cannot load Wine's driver {path}");
            return None;
        }
        // SAFETY: a handle from dlopen
        let (a, b) = unsafe {
            (
                dl_sym(h, c"__wine_unix_call_funcs"),
                dl_sym(h, c"__wine_unix_call_wow64_funcs"),
            )
        };
        if a.is_null() {
            return None;
        }
        // SAFETY: Wine's tables have funcs_count entries (C_ASSERT in coreaudio.c), and the library
        // is never unloaded
        unsafe {
            Some(Wine {
                f64: &*(a as *const [Entry; func::COUNT]),
                f32: (!b.is_null()).then(|| &*(b as *const [Entry; func::COUNT])),
            })
        }
    })
    .as_ref()
}

pub fn enabled() -> bool {
    static E: OnceLock<bool> = OnceLock::new();
    *E.get_or_init(|| {
        let on = std::env::var("VMMATE_AUDIO").is_ok_and(|v| v == "1");
        if on {
            log!("render streams in Rust (VMMATE_AUDIO=1)");
        }
        on
    })
}

/// Calls Wine's driver entry `n` (64-bit or WoW64 table).
unsafe fn fwd(n: usize, wow: bool, args: *mut c_void) -> u32 {
    let Some(w) = wine() else {
        return STATUS_NOT_IMPLEMENTED;
    };
    let t = if wow {
        match w.f32 {
            Some(t) => t,
            None => return STATUS_NOT_IMPLEMENTED,
        }
    } else {
        w.f64
    };
    // SAFETY: Wine's entry with the caller's parameter block
    unsafe { t[n](args) }
}

macro_rules! forwarders {
    ($($n:literal),*) => {
        paste_fwd!($($n),*);
    };
}
macro_rules! paste_fwd {
    ($($n:literal),*) => {
        pub const FWD64: [Entry; func::COUNT] = [$({
            unsafe extern "C" fn f(a: *mut c_void) -> u32 {
                // SAFETY: forwarded unchanged
                unsafe { fwd($n, false, a) }
            }
            f
        }),*];
        pub const FWD32: [Entry; func::COUNT] = [$({
            unsafe extern "C" fn f(a: *mut c_void) -> u32 {
                // SAFETY: forwarded unchanged
                unsafe { fwd($n, true, a) }
            }
            f
        }),*];
    };
}
forwarders!(
    0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25,
    26, 27, 28, 29, 30, 31, 32, 33, 34, 35, 36
);

/// The first u64 of every stream call's parameter block is its handle.
unsafe fn handle(args: *mut c_void) -> StreamHandle {
    // SAFETY: every stream call's block starts with the stream handle
    unsafe { *(args as *const StreamHandle) }
}

/// A 32-bit caller's pointer
fn p32<T>(p: Ptr32) -> *mut T {
    p as usize as *mut T
}

// ---- 64-bit entries ----

unsafe extern "C" fn create_stream(a: *mut c_void) -> u32 {
    // SAFETY: mmdevapi's create_stream_params
    let p = unsafe { &mut *(a as *mut CreateStreamParams) };
    if !enabled() || p.flow != E_RENDER {
        // SAFETY: forwarded unchanged
        return unsafe { fwd(func::CREATE_STREAM, false, a) };
    }
    let args = CreateArgs {
        device: p.device,
        share: p.share,
        flags: p.flags,
        duration: p.duration,
        period: p.period,
        fmt: p.fmt,
        wow64: false,
    };
    match host::create_stream(&args) {
        Ok((h, ch)) => {
            // SAFETY: mmdevapi's out pointers
            unsafe {
                *p.stream = h;
                *p.channel_count = ch;
            }
            p.result = S_OK;
        }
        Err(hr) => p.result = hr,
    }
    STATUS_SUCCESS
}

unsafe extern "C" fn create_stream32(a: *mut c_void) -> u32 {
    // SAFETY: the WoW64 create_stream block
    let p = unsafe { &mut *(a as *mut CreateStreamParams32) };
    if !enabled() || p.flow != E_RENDER {
        // SAFETY: forwarded unchanged
        return unsafe { fwd(func::CREATE_STREAM, true, a) };
    }
    let args = CreateArgs {
        device: p32(p.device),
        share: p.share,
        flags: p.flags,
        duration: p.duration,
        period: p.period,
        fmt: p32(p.fmt),
        wow64: true,
    };
    match host::create_stream(&args) {
        Ok((h, ch)) => {
            // SAFETY: the caller's 32-bit out pointers
            unsafe {
                *p32::<StreamHandle>(p.stream) = h;
                *p32::<u32>(p.channel_count) = ch;
            }
            p.result = S_OK;
        }
        Err(hr) => p.result = hr,
    }
    STATUS_SUCCESS
}

macro_rules! ours_or_fwd {
    ($a:ident, $n:expr, $wow:expr) => {
        // SAFETY: every stream call's block starts with the handle
        if !host::is_ours(unsafe { handle($a) }) {
            // SAFETY: forwarded unchanged
            return unsafe { fwd($n, $wow, $a) };
        }
    };
}

unsafe extern "C" fn release_stream(a: *mut c_void) -> u32 {
    ours_or_fwd!(a, func::RELEASE_STREAM, false);
    // SAFETY: release_stream_params
    let p = unsafe { &mut *(a as *mut ReleaseStreamParams) };
    p.result = host::release_stream(p.stream, p.timer_thread as usize);
    STATUS_SUCCESS
}

unsafe extern "C" fn release_stream32(a: *mut c_void) -> u32 {
    ours_or_fwd!(a, func::RELEASE_STREAM, true);
    // SAFETY: the WoW64 block
    let p = unsafe { &mut *(a as *mut ReleaseStreamParams32) };
    p.result = host::release_stream(p.stream, p.timer_thread as usize);
    STATUS_SUCCESS
}

macro_rules! simple {
    ($name:ident, $n:expr, $body:expr) => {
        unsafe extern "C" fn $name(a: *mut c_void) -> u32 {
            ours_or_fwd!(a, $n, false);
            // SAFETY: a stream_handle + HRESULT block (same on both widths)
            let p = unsafe { &mut *(a as *mut StreamResultParams) };
            p.result = host::with_stream(p.stream, $body).unwrap_or(E_INVALIDARG);
            STATUS_SUCCESS
        }
    };
}
unsafe extern "C" fn start(a: *mut c_void) -> u32 {
    ours_or_fwd!(a, func::START, false);
    // SAFETY: a stream_handle + HRESULT block (same on both widths)
    let p = unsafe { &mut *(a as *mut StreamResultParams) };
    p.result = if host::invalidated(p.stream) {
        AUDCLNT_E_DEVICE_INVALIDATED
    } else {
        host::start(p.stream).unwrap_or(E_INVALIDARG)
    };
    STATUS_SUCCESS
}
simple!(stop, func::STOP, |s| s.stop());
simple!(is_started, func::IS_STARTED, |s| if s.is_playing() {
    S_OK
} else {
    S_FALSE
});

unsafe extern "C" fn reset(a: *mut c_void) -> u32 {
    ours_or_fwd!(a, func::RESET, false);
    // SAFETY: a stream_handle + HRESULT block (same on both widths)
    let p = unsafe { &mut *(a as *mut StreamResultParams) };
    p.result = host::reset(p.stream).unwrap_or(E_INVALIDARG);
    STATUS_SUCCESS
}

unsafe extern "C" fn timer_loop(a: *mut c_void) -> u32 {
    ours_or_fwd!(a, func::TIMER_LOOP, false);
    // SAFETY: timer_loop_params
    host::timer_loop(unsafe { handle(a) });
    STATUS_SUCCESS
}

unsafe extern "C" fn get_render_buffer(a: *mut c_void) -> u32 {
    ours_or_fwd!(a, func::GET_RENDER_BUFFER, false);
    // SAFETY: get_render_buffer_params
    let p = unsafe { &mut *(a as *mut GetRenderBufferParams) };
    match host::get_render_buffer(p.stream, p.frames) {
        Ok(d) => {
            if !d.is_null() {
                // SAFETY: mmdevapi's out pointer
                unsafe { *p.data = d };
            }
            p.result = S_OK;
        }
        Err(hr) => p.result = hr,
    }
    STATUS_SUCCESS
}

unsafe extern "C" fn get_render_buffer32(a: *mut c_void) -> u32 {
    ours_or_fwd!(a, func::GET_RENDER_BUFFER, true);
    // SAFETY: the WoW64 block
    let p = unsafe { &mut *(a as *mut GetRenderBufferParams32) };
    match host::get_render_buffer(p.stream, p.frames) {
        Ok(d) => {
            if !d.is_null() {
                // SAFETY: the caller's out pointer; WoW64 rings lie below 2 GiB
                unsafe { *p32::<u32>(p.data) = d as usize as u32 };
            }
            p.result = S_OK;
        }
        Err(hr) => p.result = hr,
    }
    STATUS_SUCCESS
}

unsafe extern "C" fn release_render_buffer(a: *mut c_void) -> u32 {
    ours_or_fwd!(a, func::RELEASE_RENDER_BUFFER, false);
    // SAFETY: release_render_buffer_params (same on both widths)
    let p = unsafe { &mut *(a as *mut ReleaseRenderBufferParams) };
    let (w, f) = (p.written_frames, p.flags);
    p.result = host::with_stream(p.stream, |s| s.release_buffer(w, f)).unwrap_or(E_INVALIDARG);
    STATUS_SUCCESS
}

unsafe extern "C" fn is_format_supported(a: *mut c_void) -> u32 {
    // SAFETY: is_format_supported_params
    let p = unsafe { &mut *(a as *mut IsFormatSupportedParams) };
    if !enabled() || p.flow != E_RENDER {
        // SAFETY: forwarded unchanged
        return unsafe { fwd(func::IS_FORMAT_SUPPORTED, false, a) };
    }
    // SAFETY: mmdevapi's UID and validated format
    p.result = unsafe { host::is_format_supported(p.device, p.fmt_in) };
    STATUS_SUCCESS
}

unsafe extern "C" fn is_format_supported32(a: *mut c_void) -> u32 {
    // SAFETY: the WoW64 block
    let p = unsafe { &mut *(a as *mut IsFormatSupportedParams32) };
    if !enabled() || p.flow != E_RENDER {
        // SAFETY: forwarded unchanged
        return unsafe { fwd(func::IS_FORMAT_SUPPORTED, true, a) };
    }
    // SAFETY: the 32-bit caller's UID and validated format
    p.result = unsafe { host::is_format_supported(p32(p.device), p32(p.fmt_in)) };
    STATUS_SUCCESS
}

/// GetDevicePeriod: Wine's answer, with a shorter minimum for render when VMMATE_AUDIO_LOWLAT=1.
unsafe extern "C" fn get_device_period(a: *mut c_void) -> u32 {
    // SAFETY: forwarded unchanged
    let st = unsafe { fwd(func::GET_DEVICE_PERIOD, false, a) };
    // SAFETY: mmdevapi's get_device_period_params
    let p = unsafe { &*(a as *const GetDevicePeriodParams) };
    if enabled() && p.flow == E_RENDER && p.result == S_OK && !p.min_period.is_null() {
        // SAFETY: mmdevapi's UID and out pointer
        unsafe {
            if let Some(m) = host::min_period(p.device) {
                *p.min_period = m;
            }
        }
    }
    st
}

unsafe extern "C" fn get_device_period32(a: *mut c_void) -> u32 {
    // SAFETY: forwarded unchanged
    let st = unsafe { fwd(func::GET_DEVICE_PERIOD, true, a) };
    // SAFETY: the WoW64 block
    let p = unsafe { &*(a as *const GetDevicePeriodParams32) };
    if enabled() && p.flow == E_RENDER && p.result == S_OK && p.min_period != 0 {
        // SAFETY: the 32-bit caller's UID and out pointer (may be 4-aligned only)
        unsafe {
            if let Some(m) = host::min_period(p32(p.device)) {
                std::ptr::write_unaligned(p32::<i64>(p.min_period), m);
            }
        }
    }
    st
}

/// The UINT32/UINT64-out stream calls, both widths.
macro_rules! out_call {
    ($name:ident, $name32:ident, $n:expr, $ty:ty, $get:expr) => {
        unsafe extern "C" fn $name(a: *mut c_void) -> u32 {
            ours_or_fwd!(a, $n, false);
            // SAFETY: stream, result, out pointer
            let p = unsafe { &mut *(a as *mut StreamU64OutParams) };
            let v: Option<$ty> = $get(p.stream);
            match v {
                Some(v) => {
                    // SAFETY: mmdevapi's out pointer of this type
                    unsafe { *(p.out as *mut $ty) = v };
                    p.result = S_OK;
                }
                None => p.result = E_INVALIDARG,
            }
            STATUS_SUCCESS
        }
        unsafe extern "C" fn $name32(a: *mut c_void) -> u32 {
            ours_or_fwd!(a, $n, true);
            // SAFETY: the WoW64 block
            let p = unsafe { &mut *(a as *mut StreamOutParams32) };
            let v: Option<$ty> = $get(p.stream);
            match v {
                Some(v) => {
                    // SAFETY: the caller's out pointer (may be 4-aligned only)
                    unsafe { std::ptr::write_unaligned(p32::<$ty>(p.out), v) };
                    p.result = S_OK;
                }
                None => p.result = E_INVALIDARG,
            }
            STATUS_SUCCESS
        }
    };
}
out_call!(
    get_buffer_size,
    get_buffer_size32,
    func::GET_BUFFER_SIZE,
    u32,
    |h| host::with_stream(h, |s| s.bufsize_frames)
);
out_call!(
    get_current_padding,
    get_current_padding32,
    func::GET_CURRENT_PADDING,
    u32,
    |h| host::with_stream(h, |s| s.padding())
);
out_call!(
    get_next_packet_size,
    get_next_packet_size32,
    func::GET_NEXT_PACKET_SIZE,
    u32,
    |h| host::with_stream(h, |s| s.next_packet_size())
);
out_call!(
    get_frequency,
    get_frequency32,
    func::GET_FREQUENCY,
    u64,
    |h| host::with_stream(h, |s| s.frequency())
);
out_call!(
    get_latency,
    get_latency32,
    func::GET_LATENCY,
    i64,
    host::latency
);

unsafe extern "C" fn get_position(a: *mut c_void) -> u32 {
    ours_or_fwd!(a, func::GET_POSITION, false);
    // SAFETY: get_position_params
    let p = unsafe { &mut *(a as *mut GetPositionParams) };
    if p.device != 0 {
        p.result = E_NOTIMPL;
        return STATUS_SUCCESS;
    }
    match host::position(p.stream) {
        Some((pos, t)) => {
            // SAFETY: mmdevapi's out pointers (qpctime optional)
            unsafe {
                *p.pos = pos;
                if !p.qpctime.is_null() {
                    *p.qpctime = t;
                }
            }
            p.result = S_OK;
        }
        None => p.result = E_INVALIDARG,
    }
    STATUS_SUCCESS
}

unsafe extern "C" fn get_position32(a: *mut c_void) -> u32 {
    ours_or_fwd!(a, func::GET_POSITION, true);
    // SAFETY: the WoW64 block
    let p = unsafe { &mut *(a as *mut GetPositionParams32) };
    if p.device != 0 {
        p.result = E_NOTIMPL;
        return STATUS_SUCCESS;
    }
    match host::position(p.stream) {
        Some((pos, t)) => {
            // SAFETY: the caller's out pointers
            unsafe {
                std::ptr::write_unaligned(p32::<u64>(p.pos), pos);
                if p.qpctime != 0 {
                    std::ptr::write_unaligned(p32::<u64>(p.qpctime), t);
                }
            }
            p.result = S_OK;
        }
        None => p.result = E_INVALIDARG,
    }
    STATUS_SUCCESS
}

fn set_volumes_impl(h: StreamHandle, master: f32, vols: *const f32, session: *const f32) {
    host::with_stream(h, |s| {
        let n = s.fmt.channels as usize;
        // SAFETY: mmdevapi passes one volume per channel in each array
        let (v, ss) = unsafe {
            (
                if vols.is_null() {
                    &[][..]
                } else {
                    std::slice::from_raw_parts(vols, n)
                },
                if session.is_null() {
                    &[][..]
                } else {
                    std::slice::from_raw_parts(session, n)
                },
            )
        };
        s.set_volumes(master, v, ss);
    });
}

unsafe extern "C" fn set_volumes(a: *mut c_void) -> u32 {
    ours_or_fwd!(a, func::SET_VOLUMES, false);
    // SAFETY: set_volumes_params
    let p = unsafe { &*(a as *const SetVolumesParams) };
    set_volumes_impl(p.stream, p.master_volume, p.volumes, p.session_volumes);
    STATUS_SUCCESS
}

unsafe extern "C" fn set_volumes32(a: *mut c_void) -> u32 {
    ours_or_fwd!(a, func::SET_VOLUMES, true);
    // SAFETY: the WoW64 block
    let p = unsafe { &*(a as *const SetVolumesParams32) };
    set_volumes_impl(
        p.stream,
        p.master_volume,
        p32(p.volumes),
        p32(p.session_volumes),
    );
    STATUS_SUCCESS
}

unsafe extern "C" fn set_event_handle(a: *mut c_void) -> u32 {
    ours_or_fwd!(a, func::SET_EVENT_HANDLE, false);
    // SAFETY: set_event_handle_params
    let p = unsafe { &mut *(a as *mut SetEventHandleParams) };
    p.result = host::set_event(p.stream, p.event as usize);
    STATUS_SUCCESS
}

unsafe extern "C" fn set_event_handle32(a: *mut c_void) -> u32 {
    ours_or_fwd!(a, func::SET_EVENT_HANDLE, true);
    // SAFETY: the WoW64 block
    let p = unsafe { &mut *(a as *mut SetEventHandleParams32) };
    p.result = host::set_event(p.stream, p.event as usize);
    STATUS_SUCCESS
}

unsafe extern "C" fn set_sample_rate(a: *mut c_void) -> u32 {
    ours_or_fwd!(a, func::SET_SAMPLE_RATE, false);
    // SAFETY: set_sample_rate_params (same on both widths)
    let p = unsafe { &mut *(a as *mut SetSampleRateParams) };
    p.result = host::set_sample_rate(p.stream, p.rate);
    STATUS_SUCCESS
}

unsafe extern "C" fn set_sample_rate32(a: *mut c_void) -> u32 {
    ours_or_fwd!(a, func::SET_SAMPLE_RATE, true);
    // SAFETY: same layout as the 64-bit block
    unsafe { set_sample_rate(a) }
}

/// PROCESS_DETACH: our units stopped, then Wine's driver detaches.
unsafe extern "C" fn process_detach(a: *mut c_void) -> u32 {
    host::shutdown();
    // SAFETY: forwarded unchanged
    unsafe { fwd(func::PROCESS_DETACH, false, a) }
}

unsafe extern "C" fn process_detach32(a: *mut c_void) -> u32 {
    host::shutdown();
    // SAFETY: forwarded unchanged
    unsafe { fwd(func::PROCESS_DETACH, true, a) }
}

const fn table(wow: bool) -> [Entry; func::COUNT] {
    let mut t = if wow { FWD32 } else { FWD64 };
    t[func::PROCESS_DETACH] = if wow {
        process_detach32
    } else {
        process_detach
    };
    t[func::CREATE_STREAM] = if wow { create_stream32 } else { create_stream };
    t[func::RELEASE_STREAM] = if wow {
        release_stream32
    } else {
        release_stream
    };
    t[func::START] = start;
    t[func::STOP] = stop;
    t[func::RESET] = reset;
    t[func::IS_STARTED] = is_started;
    t[func::TIMER_LOOP] = timer_loop;
    t[func::GET_RENDER_BUFFER] = if wow {
        get_render_buffer32
    } else {
        get_render_buffer
    };
    t[func::RELEASE_RENDER_BUFFER] = release_render_buffer;
    t[func::IS_FORMAT_SUPPORTED] = if wow {
        is_format_supported32
    } else {
        is_format_supported
    };
    t[func::GET_DEVICE_PERIOD] = if wow {
        get_device_period32
    } else {
        get_device_period
    };
    t[func::GET_BUFFER_SIZE] = if wow {
        get_buffer_size32
    } else {
        get_buffer_size
    };
    t[func::GET_CURRENT_PADDING] = if wow {
        get_current_padding32
    } else {
        get_current_padding
    };
    t[func::GET_NEXT_PACKET_SIZE] = if wow {
        get_next_packet_size32
    } else {
        get_next_packet_size
    };
    t[func::GET_FREQUENCY] = if wow { get_frequency32 } else { get_frequency };
    t[func::GET_LATENCY] = if wow { get_latency32 } else { get_latency };
    t[func::GET_POSITION] = if wow { get_position32 } else { get_position };
    t[func::SET_VOLUMES] = if wow { set_volumes32 } else { set_volumes };
    t[func::SET_EVENT_HANDLE] = if wow {
        set_event_handle32
    } else {
        set_event_handle
    };
    t[func::SET_SAMPLE_RATE] = if wow {
        set_sample_rate32
    } else {
        set_sample_rate
    };
    t
}

/// ntdll.so's lookup for 64-bit callers (MemoryWineUnixFuncs)
#[unsafe(no_mangle)]
pub static __wine_unix_call_funcs: [Entry; func::COUNT] = table(false);

/// ntdll.so's lookup for 32-bit (WoW64) callers (MemoryWineUnixWow64Funcs)
#[unsafe(no_mangle)]
pub static __wine_unix_call_wow64_funcs: [Entry; func::COUNT] = table(true);

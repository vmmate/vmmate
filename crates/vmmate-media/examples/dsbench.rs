//! dsbench.exe: DirectShow playback probe for the cutscene panel (docs/designs/mfplat-rust.md
//! §10, the decoding parser). Builds the graph a DirectShow game's player builds for a file
//! (the File Source, then intelligent connect to qedit's Sample Grabber, which pulls in whatever
//! parser and decoders the filter mapper offers), ends it in a Null Renderer, runs it without a
//! clock and counts what reaches the grabber. Test tool only, never shipped.
//!
//!   dsbench.exe <file> [seconds] [--audio]
//!
//! Output: one line `dsbench frames=N wall_s=W first_frame_ms=F event=E stream=video|audio`;
//! for audio `frames` are PCM frames (bytes / block alignment). A graph that cannot be built
//! prints `dsbench error <step> <hresult>` and exits 1.

#[cfg(not(windows))]
fn main() {
    eprintln!(
        "dsbench is a Windows program (cargo build --example dsbench --target x86_64-pc-windows-gnu)"
    );
}

#[cfg(windows)]
fn main() {
    if let Err((step, e)) = win::run() {
        println!("dsbench error {step} {:#010x}", e.code().0 as u32);
        std::process::exit(1);
    }
}

#[cfg(windows)]
mod win {
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Instant;
    use windows::Win32::Foundation::{E_NOINTERFACE, E_POINTER, S_OK};
    use windows::Win32::Media::DirectShow::{
        IBaseFilter, IGraphBuilder, IMediaControl, IMediaEvent, IMediaFilter, IMediaSample, IPin,
        PIN_DIRECTION, PINDIR_INPUT, PINDIR_OUTPUT,
    };
    use windows::Win32::Media::MediaFoundation::{
        AM_MEDIA_TYPE, CLSID_FilterGraph, MEDIATYPE_Audio, MEDIATYPE_Video,
    };
    use windows::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
    };
    use windows_core::{BOOL, GUID, HRESULT, HSTRING, IUnknown, IUnknown_Vtbl, Interface};

    const CLSID_SAMPLE_GRABBER: GUID = GUID::from_u128(0xc1f400a0_3f08_11d3_9f0b_006008039e37);
    const CLSID_NULL_RENDERER: GUID = GUID::from_u128(0xc1f400a4_3f08_11d3_9f0b_006008039e37);
    const IID_SAMPLE_GRABBER: GUID = GUID::from_u128(0x6b652fff_11fe_4fce_92ad_0266b5d7c78f);
    const IID_SAMPLE_GRABBER_CB: GUID = GUID::from_u128(0x0579154a_2b53_4994_b0d0_e773148eff85);

    /// qedit.h's ISampleGrabber (not in the windows crate).
    #[repr(C)]
    struct GrabberVtbl {
        base: IUnknown_Vtbl,
        set_one_shot: unsafe extern "system" fn(*mut c_void, BOOL) -> HRESULT,
        set_media_type: unsafe extern "system" fn(*mut c_void, *const AM_MEDIA_TYPE) -> HRESULT,
        get_connected_media_type:
            unsafe extern "system" fn(*mut c_void, *mut AM_MEDIA_TYPE) -> HRESULT,
        set_buffer_samples: unsafe extern "system" fn(*mut c_void, BOOL) -> HRESULT,
        get_current_buffer: unsafe extern "system" fn(*mut c_void, *mut i32, *mut i32) -> HRESULT,
        get_current_sample: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> HRESULT,
        set_callback: unsafe extern "system" fn(*mut c_void, *mut c_void, i32) -> HRESULT,
    }

    /// ISampleGrabberCB: a static object counting samples and bytes.
    #[repr(C)]
    struct CbVtbl {
        base: IUnknown_Vtbl,
        sample_cb: unsafe extern "system" fn(*mut c_void, f64, *mut c_void) -> HRESULT,
        buffer_cb: unsafe extern "system" fn(*mut c_void, f64, *mut u8, i32) -> HRESULT,
    }

    static SAMPLES: AtomicU64 = AtomicU64::new(0);
    static BYTES: AtomicU64 = AtomicU64::new(0);
    /// Milliseconds from the start of the run to the first sample (0: none yet).
    static FIRST_MS: AtomicU64 = AtomicU64::new(0);
    static mut START: Option<Instant> = None;

    unsafe extern "system" fn cb_qi(
        this: *mut c_void,
        iid: *const GUID,
        out: *mut *mut c_void,
    ) -> HRESULT {
        if iid.is_null() || out.is_null() {
            return E_POINTER;
        }
        // SAFETY: checked pointers.
        unsafe {
            if *iid == IUnknown::IID || *iid == IID_SAMPLE_GRABBER_CB {
                *out = this;
                return S_OK;
            }
            *out = std::ptr::null_mut();
        }
        E_NOINTERFACE
    }
    unsafe extern "system" fn cb_ref(_: *mut c_void) -> u32 {
        1
    }
    unsafe extern "system" fn sample_cb(_: *mut c_void, _: f64, s: *mut c_void) -> HRESULT {
        // SAFETY: the grabber passes a live sample for the call.
        if let Some(s) = unsafe { IMediaSample::from_raw_borrowed(&s) } {
            // SAFETY: a live sample.
            let n = unsafe { s.GetActualDataLength() }.max(0) as u64;
            BYTES.fetch_add(n, Ordering::Relaxed);
        }
        if SAMPLES.fetch_add(1, Ordering::Relaxed) == 0 {
            // SAFETY: START is written once before the graph runs.
            let start = unsafe { *std::ptr::addr_of!(START) };
            let ms = start.map_or(0, |t| t.elapsed().as_millis() as u64).max(1);
            FIRST_MS.store(ms, Ordering::Relaxed);
        }
        S_OK
    }
    unsafe extern "system" fn buffer_cb(_: *mut c_void, _: f64, _: *mut u8, _: i32) -> HRESULT {
        S_OK
    }
    static CB_VTBL: CbVtbl = CbVtbl {
        base: IUnknown_Vtbl {
            QueryInterface: cb_qi,
            AddRef: cb_ref,
            Release: cb_ref,
        },
        sample_cb,
        buffer_cb,
    };
    #[repr(C)]
    struct Cb {
        vtbl: &'static CbVtbl,
    }
    static CB: Cb = Cb { vtbl: &CB_VTBL };

    type Step = (&'static str, windows_core::Error);

    fn at<T>(step: &'static str, r: windows_core::Result<T>) -> Result<T, Step> {
        r.map_err(|e| (step, e))
    }

    fn hr(step: &'static str, h: HRESULT) -> Result<(), Step> {
        at(step, h.ok())
    }

    /// The filter's first pin in direction `dir` that is not connected yet.
    fn free_pin(f: &IBaseFilter, dir: PIN_DIRECTION) -> Option<IPin> {
        // SAFETY: plain COM calls on live objects.
        unsafe {
            let e = f.EnumPins().ok()?;
            loop {
                let mut p = [None];
                if e.Next(&mut p, None) != S_OK {
                    return None;
                }
                let p = p[0].take()?;
                if p.QueryDirection().ok() == Some(dir) && p.ConnectedTo().is_err() {
                    return Some(p);
                }
            }
        }
    }

    pub fn run() -> Result<(), Step> {
        let args: Vec<String> = std::env::args().collect();
        let file = args.get(1).cloned().unwrap_or_default();
        let secs: u32 = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(30);
        let audio = args.iter().any(|a| a == "--audio");
        // SAFETY: COM set-up and calls on the objects made here; the grabber's vtable is
        // qedit.h's layout; the callback object is static.
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let graph: IGraphBuilder = at(
                "graph",
                CoCreateInstance(&CLSID_FilterGraph, None, CLSCTX_INPROC_SERVER),
            )?;
            let src = at(
                "source",
                graph.AddSourceFilter(&HSTRING::from(file.as_str()), &HSTRING::from("source")),
            )?;
            let grab: IBaseFilter = at(
                "grabber",
                CoCreateInstance(&CLSID_SAMPLE_GRABBER, None, CLSCTX_INPROC_SERVER),
            )?;
            let null: IBaseFilter = at(
                "null renderer",
                CoCreateInstance(&CLSID_NULL_RENDERER, None, CLSCTX_INPROC_SERVER),
            )?;
            at(
                "add grabber",
                graph.AddFilter(&grab, &HSTRING::from("grabber")),
            )?;
            at("add null", graph.AddFilter(&null, &HSTRING::from("null")))?;
            let sg: IUnknown = at("grabber iface", grab.cast::<IUnknown>())?;
            let mut raw = std::ptr::null_mut();
            hr("grabber iface", sg.query(&IID_SAMPLE_GRABBER, &mut raw))?;
            let sg_vt = &**(raw as *mut *const GrabberVtbl);
            let mt = AM_MEDIA_TYPE {
                majortype: if audio {
                    MEDIATYPE_Audio
                } else {
                    MEDIATYPE_Video
                },
                ..Default::default()
            };
            hr("grabber type", (sg_vt.set_media_type)(raw, &mt))?;
            hr(
                "grabber buffering",
                (sg_vt.set_buffer_samples)(raw, BOOL::from(false)),
            )?;
            hr(
                "grabber callback",
                (sg_vt.set_callback)(raw, &CB as *const Cb as *mut c_void, 0),
            )?;
            let (Some(src_out), Some(grab_in)) =
                (free_pin(&src, PINDIR_OUTPUT), free_pin(&grab, PINDIR_INPUT))
            else {
                return Err(("pins", E_POINTER.into()));
            };
            at("connect", graph.Connect(&src_out, &grab_in))?;
            let (Some(grab_out), Some(null_in)) = (
                free_pin(&grab, PINDIR_OUTPUT),
                free_pin(&null, PINDIR_INPUT),
            ) else {
                return Err(("pins", E_POINTER.into()));
            };
            at("connect null", graph.Connect(&grab_out, &null_in))?;
            // the connected type's block alignment (audio frames)
            let mut cmt = AM_MEDIA_TYPE::default();
            let mut align = 1u64;
            if (sg_vt.get_connected_media_type)(raw, &mut cmt).is_ok() {
                if audio && cmt.cbFormat >= 14 && !cmt.pbFormat.is_null() {
                    let b = std::slice::from_raw_parts(cmt.pbFormat, 14);
                    align = u16::from_le_bytes([b[12], b[13]]).max(1) as u64;
                }
                if !cmt.pbFormat.is_null() {
                    CoTaskMemFree(Some(cmt.pbFormat as *const c_void));
                }
            }
            (sg_vt.base.Release)(raw);
            // unpaced: no reference clock
            if let Ok(mf) = graph.cast::<IMediaFilter>() {
                let _ = mf.SetSyncSource(None);
            }
            let control: IMediaControl = at("control", graph.cast())?;
            let events: IMediaEvent = at("events", graph.cast())?;
            START = Some(Instant::now());
            let t0 = Instant::now();
            at("run", control.Run())?;
            // E_ABORT (timed out) or the completion event's code
            let code = events
                .WaitForCompletion((secs * 1000) as i32)
                .unwrap_or_else(|e| e.code().0);
            let _ = control.Stop();
            let wall = t0.elapsed().as_secs_f64();
            let frames = if audio {
                BYTES.load(Ordering::Relaxed) / align
            } else {
                SAMPLES.load(Ordering::Relaxed)
            };
            println!(
                "dsbench frames={frames} wall_s={wall:.3} first_frame_ms={} event={code:#x} stream={}",
                FIRST_MS.load(Ordering::Relaxed),
                if audio { "audio" } else { "video" }
            );
        }
        Ok(())
    }
}

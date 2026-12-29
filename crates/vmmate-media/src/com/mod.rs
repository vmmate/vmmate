//! The Windows side: COM classes behind the Windows class IDs, and the DLL exports
//! (`DllGetClassObject`, `DllRegisterServer`, ...). Written from Microsoft's Media Foundation
//! documentation; Wine's tests are the behavioural oracle.
//!
//! The COM objects are hand-built (vtable first) rather than `#[implement]`ed, so every
//! out-pointer is checked and each method returns exactly the HRESULTs Windows' classes do.

mod aac;
mod dsbase;
mod dsdecode;
mod dshow;
mod h264;
mod h264enc;
mod mp4sink;
mod mpegdec;
mod native;
mod resampler;
mod types;
mod vfw;
mod vproc;
mod wm;
mod wmdemux;
mod wmobj;
mod wmreader;
mod wmtypes;
mod zerocopy;

use std::ffi::c_void;
use std::sync::atomic::{AtomicU32, Ordering};
use windows::Win32::Foundation::{
    CLASS_E_CLASSNOTAVAILABLE, CLASS_E_NOAGGREGATION, E_FAIL, E_NOINTERFACE, E_POINTER, HMODULE,
    S_FALSE, S_OK,
};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::IClassFactory;
use windows::Win32::System::LibraryLoader::GetModuleFileNameW;
use windows::Win32::System::Registry::{
    HKEY, KEY_WRITE, REG_OPTION_NON_VOLATILE, REG_SAM_FLAGS, REG_SZ, RegCloseKey, RegCreateKeyExW,
    RegDeleteTreeW, RegSetValueExW,
};
use windows_core::{GUID, HRESULT, IUnknown, Interface, PCWSTR, w};

/// i686: the pinned mingw-w64 toolchain unwinds with SJLJ and has no DWARF `_Unwind_Resume`,
/// which std's precompiled landing pads reference. Nothing unwinds here (panic = "abort" and no
/// foreign exceptions cross this DLL), so the symbol only has to exist. Test harnesses unwind and
/// take the real one from a DWARF libgcc_eh (Ubuntu's; engine/README.md).
#[cfg(all(target_arch = "x86", panic = "abort"))]
#[unsafe(no_mangle)]
pub extern "C" fn _Unwind_Resume() -> ! {
    std::process::abort()
}

/// This DLL's module handle (DllMain), for its path in the registry.
static mut MODULE: HMODULE = HMODULE(std::ptr::null_mut());

#[unsafe(no_mangle)]
extern "system" fn DllMain(module: HMODULE, reason: u32, _reserved: *mut c_void) -> i32 {
    if reason == 1 {
        // SAFETY: written once, at process attach, before any other export runs.
        unsafe { MODULE = module };
    }
    1
}

/// The classes this DLL serves.
const CLASSES: &[(GUID, &str)] = &[
    (CLSID_MSH264DecoderMFT, "Microsoft H264 Video Decoder MFT"),
    (CLSID_MSAACDecMFT, "Microsoft AAC Audio Decoder MFT"),
    (vproc::CLSID_COLOR_CONVERT_DMO, "Color Converter MFT"),
    (CLSID_VideoProcessorMFT, "Microsoft Video Processor MFT"),
    (CLSID_MSH264EncoderMFT, "H264 Encoder MFT"),
    (wmtypes::CLSID_WMA_DECODER, "WMAudio Decoder MFT"),
    (wmtypes::CLSID_WMV_DECODER, "WMVideo Decoder MFT"),
    (resampler::CLSID_RESAMPLER, "Resampler MFT"),
    (mp4sink::CLSID_MPEG4_SINK_FACTORY, "MFMPEG4SinkClassFactory"),
    (dshow::CLSID_WG_AVI_SPLITTER, "AVI Splitter"),
    (dshow::CLSID_WG_WAVE_PARSER, "Wave Parser"),
    (dshow::CLSID_WG_MPEG1_SPLITTER, "MPEG-I Stream Splitter"),
    (mpegdec::CLSID_WG_MPEG_VIDEO_DECODER, "MPEG Video Decoder"),
    (
        dsdecode::CLSID_DECODEBIN_PARSER,
        "GStreamer splitter filter",
    ),
    // HEVC, VP9 and AV1 on the H.264 transform's code (h264::Kind), VideoToolbox underneath
    (CLSID_MSH265DecoderMFT, "Microsoft H265 Video Decoder MFT"),
    (CLSID_MSVPxDecoder, "Microsoft VP9 Video Decoder MFT"),
    (
        h264::CLSID_VMMATE_AV1_DECODER,
        "vmmate AV1 Video Decoder MFT",
    ),
    // Opus on the AAC transform's code (aac::Kind), AudioToolbox underneath
    (
        aac::CLSID_MS_OPUS_DECODER,
        "Microsoft Opus Audio Decoder MFT",
    ),
    // Vorbis on the same transform (aac::Kind::Vorbis), lewton on the native side
    (
        aac::CLSID_VMMATE_VORBIS_DECODER,
        "vmmate Vorbis Audio Decoder MFT",
    ),
];

/// Classes served, and registered, only while the gap paths are on (`crate::gaps`, at registration time
/// for the registry and MFT/DMO entries): Microsoft's MPEG-4 Part 2 decoder, both faces on the
/// Windows Media decoder object (`wm::Kind::Mpeg4`).
const GAP_CLASSES: &[(GUID, &str)] = &[
    (wmtypes::CLSID_MPEG4_DECODER_MFT, "Mpeg4s Decoder MFT"),
    (wmtypes::CLSID_MPEG4_DECODER_DMO, "Mpeg4s Decoder DMO"),
];

fn is_mpeg4_class(clsid: &GUID) -> bool {
    *clsid == wmtypes::CLSID_MPEG4_DECODER_MFT || *clsid == wmtypes::CLSID_MPEG4_DECODER_DMO
}

/// The video decoders sharing the H.264 transform, by class.
fn video_kind(clsid: &GUID) -> Option<h264::Kind> {
    [
        (CLSID_MSH265DecoderMFT, h264::Kind::Hevc),
        (CLSID_MSVPxDecoder, h264::Kind::Vp9),
        (h264::CLSID_VMMATE_AV1_DECODER, h264::Kind::Av1),
    ]
    .iter()
    .find(|(c, _)| c == clsid)
    .map(|&(_, k)| k)
}

/// `IClassFactory`, one static instance per class.
#[repr(C)]
struct Factory {
    vtbl: &'static FactoryVtbl,
    clsid: GUID,
}

#[repr(C)]
struct FactoryVtbl {
    query_interface:
        unsafe extern "system" fn(*mut Factory, *const GUID, *mut *mut c_void) -> HRESULT,
    add_ref: unsafe extern "system" fn(*mut Factory) -> u32,
    release: unsafe extern "system" fn(*mut Factory) -> u32,
    create_instance: unsafe extern "system" fn(
        *mut Factory,
        *mut c_void,
        *const GUID,
        *mut *mut c_void,
    ) -> HRESULT,
    lock_server: unsafe extern "system" fn(*mut Factory, i32) -> HRESULT,
}

static LOCKS: AtomicU32 = AtomicU32::new(0);

unsafe extern "system" fn factory_qi(
    this: *mut Factory,
    iid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    if out.is_null() || iid.is_null() {
        return E_POINTER;
    }
    // SAFETY: checked pointers.
    unsafe {
        if *iid == IUnknown::IID || *iid == IClassFactory::IID {
            *out = this as *mut c_void;
            S_OK
        } else {
            *out = std::ptr::null_mut();
            E_NOINTERFACE
        }
    }
}

unsafe extern "system" fn factory_add_ref(_: *mut Factory) -> u32 {
    2 // static object
}

unsafe extern "system" fn factory_release(_: *mut Factory) -> u32 {
    1
}

unsafe extern "system" fn factory_create(
    this: *mut Factory,
    outer: *mut c_void,
    iid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    if out.is_null() || iid.is_null() {
        return E_POINTER;
    }
    // SAFETY: checked pointers; `this` is one of the static factories.
    unsafe {
        *out = std::ptr::null_mut();
        // Pure-Rust classes: no native media library needed.
        if (*this).clsid == resampler::CLSID_RESAMPLER {
            // aggregatable: DirectShow's DMO wrapper aggregates its DMO
            return resampler::create(outer, &*iid, out);
        }
        // DirectShow splitters: pure Rust; quartz's public factories aggregate them.
        if (*this).clsid == dshow::CLSID_WG_AVI_SPLITTER {
            return dshow::create(&dshow::AVI, outer, &*iid, out);
        }
        if (*this).clsid == dshow::CLSID_WG_WAVE_PARSER {
            return dshow::create(&dshow::WAVE, outer, &*iid, out);
        }
        // The MPEG-1 splitter only with the MPEG video decoder (VideoToolbox through the engine's
        // native library): without it a graph would render an MPEG file's audio alone.
        if (*this).clsid == dshow::CLSID_WG_MPEG1_SPLITTER {
            if !mpegdec::available() {
                return E_FAIL;
            }
            return dshow::create(&dshow::MPEG1, outer, &*iid, out);
        }
        if (*this).clsid == mpegdec::CLSID_WG_MPEG_VIDEO_DECODER {
            return mpegdec::create(outer, &*iid, out);
        }
        // The decoding parser (MP4/Matroska in, decoded video and PCM out): its decoders are
        // the native library's, so it is not created without one.
        if (*this).clsid == dsdecode::CLSID_DECODEBIN_PARSER {
            if !native::available() {
                return E_FAIL;
            }
            return dshow::create(&dshow::DECODEBIN, outer, &*iid, out);
        }
        if (*this).clsid == mp4sink::CLSID_MPEG4_SINK_FACTORY {
            if !outer.is_null() {
                return CLASS_E_NOAGGREGATION;
            }
            return mp4sink::create_factory(&*iid, out);
        }
        if let Some(hr) = vproc::create_v2(&(*this).clsid, outer.cast(), &*iid, out) {
            return hr;
        }
        if !native::available() {
            // No native media library in this engine: let the caller fall back.
            return E_FAIL;
        }
        // The Windows Media decoders are aggregatable (DirectShow's DMO wrapper aggregates them).
        if (*this).clsid == wmtypes::CLSID_WMA_DECODER {
            return wm::create(wm::Kind::Wma, outer, &*iid, out);
        }
        if (*this).clsid == wmtypes::CLSID_WMV_DECODER {
            return wm::create(wm::Kind::Wmv, outer, &*iid, out);
        }
        if is_mpeg4_class(&(*this).clsid) {
            if !crate::gaps() {
                return CLASS_E_CLASSNOTAVAILABLE;
            }
            return wm::create(wm::Kind::Mpeg4, outer, &*iid, out);
        }
        if !outer.is_null() {
            return CLASS_E_NOAGGREGATION;
        }
        if (*this).clsid == CLSID_MSH264DecoderMFT {
            return h264::create(&*iid, out);
        }
        if let Some(kind) = video_kind(&(*this).clsid) {
            return h264::create_kind(kind, &*iid, out);
        }
        if (*this).clsid == CLSID_MSAACDecMFT {
            return aac::create(&*iid, out);
        }
        if (*this).clsid == aac::CLSID_MS_OPUS_DECODER {
            return aac::create_kind(aac::Kind::Opus, &*iid, out);
        }
        if (*this).clsid == aac::CLSID_VMMATE_VORBIS_DECODER {
            return aac::create_kind(aac::Kind::Vorbis, &*iid, out);
        }
        if (*this).clsid == vproc::CLSID_COLOR_CONVERT_DMO {
            return vproc::create(vproc::Kind::ColorConverter, &*iid, out);
        }
        if (*this).clsid == CLSID_VideoProcessorMFT {
            return vproc::create(vproc::Kind::VideoProcessor, &*iid, out);
        }
        if (*this).clsid == CLSID_MSH264EncoderMFT {
            return h264enc::create(&*iid, out);
        }
        CLASS_E_CLASSNOTAVAILABLE
    }
}

unsafe extern "system" fn factory_lock(_: *mut Factory, lock: i32) -> HRESULT {
    if lock != 0 {
        LOCKS.fetch_add(1, Ordering::Relaxed);
    } else {
        LOCKS.fetch_sub(1, Ordering::Relaxed);
    }
    S_OK
}

static FACTORY_VTBL: FactoryVtbl = FactoryVtbl {
    query_interface: factory_qi,
    add_ref: factory_add_ref,
    release: factory_release,
    create_instance: factory_create,
    lock_server: factory_lock,
};

struct StaticFactory(std::cell::UnsafeCell<Factory>);
// SAFETY: the factory is immutable after construction; its methods only read `clsid`.
unsafe impl Sync for StaticFactory {}

static H264_FACTORY: StaticFactory = StaticFactory(std::cell::UnsafeCell::new(Factory {
    vtbl: &FACTORY_VTBL,
    clsid: CLSID_MSH264DecoderMFT,
}));
static AAC_FACTORY: StaticFactory = StaticFactory(std::cell::UnsafeCell::new(Factory {
    vtbl: &FACTORY_VTBL,
    clsid: CLSID_MSAACDecMFT,
}));
static OPUS_FACTORY: StaticFactory = StaticFactory(std::cell::UnsafeCell::new(Factory {
    vtbl: &FACTORY_VTBL,
    clsid: aac::CLSID_MS_OPUS_DECODER,
}));
static VORBIS_FACTORY: StaticFactory = StaticFactory(std::cell::UnsafeCell::new(Factory {
    vtbl: &FACTORY_VTBL,
    clsid: aac::CLSID_VMMATE_VORBIS_DECODER,
}));
static CC_FACTORY: StaticFactory = StaticFactory(std::cell::UnsafeCell::new(Factory {
    vtbl: &FACTORY_VTBL,
    clsid: vproc::CLSID_COLOR_CONVERT_DMO,
}));
static VP_FACTORY: StaticFactory = StaticFactory(std::cell::UnsafeCell::new(Factory {
    vtbl: &FACTORY_VTBL,
    clsid: CLSID_VideoProcessorMFT,
}));
static ENC_FACTORY: StaticFactory = StaticFactory(std::cell::UnsafeCell::new(Factory {
    vtbl: &FACTORY_VTBL,
    clsid: CLSID_MSH264EncoderMFT,
}));
static WMA_FACTORY: StaticFactory = StaticFactory(std::cell::UnsafeCell::new(Factory {
    vtbl: &FACTORY_VTBL,
    clsid: wmtypes::CLSID_WMA_DECODER,
}));
static WMV_FACTORY: StaticFactory = StaticFactory(std::cell::UnsafeCell::new(Factory {
    vtbl: &FACTORY_VTBL,
    clsid: wmtypes::CLSID_WMV_DECODER,
}));
static MPEG4_MFT_FACTORY: StaticFactory = StaticFactory(std::cell::UnsafeCell::new(Factory {
    vtbl: &FACTORY_VTBL,
    clsid: wmtypes::CLSID_MPEG4_DECODER_MFT,
}));
static MPEG4_DMO_FACTORY: StaticFactory = StaticFactory(std::cell::UnsafeCell::new(Factory {
    vtbl: &FACTORY_VTBL,
    clsid: wmtypes::CLSID_MPEG4_DECODER_DMO,
}));
static RESAMPLER_FACTORY: StaticFactory = StaticFactory(std::cell::UnsafeCell::new(Factory {
    vtbl: &FACTORY_VTBL,
    clsid: resampler::CLSID_RESAMPLER,
}));
static MP4SINK_FACTORY: StaticFactory = StaticFactory(std::cell::UnsafeCell::new(Factory {
    vtbl: &FACTORY_VTBL,
    clsid: mp4sink::CLSID_MPEG4_SINK_FACTORY,
}));

static AVI_FACTORY: StaticFactory = StaticFactory(std::cell::UnsafeCell::new(Factory {
    vtbl: &FACTORY_VTBL,
    clsid: dshow::CLSID_WG_AVI_SPLITTER,
}));
static WAVE_FACTORY: StaticFactory = StaticFactory(std::cell::UnsafeCell::new(Factory {
    vtbl: &FACTORY_VTBL,
    clsid: dshow::CLSID_WG_WAVE_PARSER,
}));
static MPEG1_FACTORY: StaticFactory = StaticFactory(std::cell::UnsafeCell::new(Factory {
    vtbl: &FACTORY_VTBL,
    clsid: dshow::CLSID_WG_MPEG1_SPLITTER,
}));
static MPEGDEC_FACTORY: StaticFactory = StaticFactory(std::cell::UnsafeCell::new(Factory {
    vtbl: &FACTORY_VTBL,
    clsid: mpegdec::CLSID_WG_MPEG_VIDEO_DECODER,
}));
static DECODEBIN_FACTORY: StaticFactory = StaticFactory(std::cell::UnsafeCell::new(Factory {
    vtbl: &FACTORY_VTBL,
    clsid: dsdecode::CLSID_DECODEBIN_PARSER,
}));
static HEVC_FACTORY: StaticFactory = StaticFactory(std::cell::UnsafeCell::new(Factory {
    vtbl: &FACTORY_VTBL,
    clsid: CLSID_MSH265DecoderMFT,
}));
static VP9_FACTORY: StaticFactory = StaticFactory(std::cell::UnsafeCell::new(Factory {
    vtbl: &FACTORY_VTBL,
    clsid: CLSID_MSVPxDecoder,
}));
static AV1_FACTORY: StaticFactory = StaticFactory(std::cell::UnsafeCell::new(Factory {
    vtbl: &FACTORY_VTBL,
    clsid: h264::CLSID_VMMATE_AV1_DECODER,
}));

/// # Safety
/// COM contract: valid `clsid`/`iid` pointers, `out` writable.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn DllGetClassObject(
    clsid: *const GUID,
    iid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    if clsid.is_null() || iid.is_null() || out.is_null() {
        return E_POINTER;
    }
    // SAFETY: checked pointers.
    unsafe {
        *out = std::ptr::null_mut();
        if *clsid == CLSID_MSH264DecoderMFT {
            return factory_qi(H264_FACTORY.0.get(), iid, out);
        }
        if *clsid == CLSID_MSAACDecMFT {
            return factory_qi(AAC_FACTORY.0.get(), iid, out);
        }
        if *clsid == aac::CLSID_MS_OPUS_DECODER {
            return factory_qi(OPUS_FACTORY.0.get(), iid, out);
        }
        if *clsid == aac::CLSID_VMMATE_VORBIS_DECODER {
            return factory_qi(VORBIS_FACTORY.0.get(), iid, out);
        }
        if *clsid == vproc::CLSID_COLOR_CONVERT_DMO {
            return factory_qi(CC_FACTORY.0.get(), iid, out);
        }
        if *clsid == CLSID_VideoProcessorMFT {
            return factory_qi(VP_FACTORY.0.get(), iid, out);
        }
        if *clsid == CLSID_MSH264EncoderMFT {
            return factory_qi(ENC_FACTORY.0.get(), iid, out);
        }
        if *clsid == wmtypes::CLSID_WMA_DECODER {
            return factory_qi(WMA_FACTORY.0.get(), iid, out);
        }
        if *clsid == wmtypes::CLSID_WMV_DECODER {
            return factory_qi(WMV_FACTORY.0.get(), iid, out);
        }
        if *clsid == wmtypes::CLSID_MPEG4_DECODER_MFT && crate::gaps() {
            return factory_qi(MPEG4_MFT_FACTORY.0.get(), iid, out);
        }
        if *clsid == wmtypes::CLSID_MPEG4_DECODER_DMO && crate::gaps() {
            return factory_qi(MPEG4_DMO_FACTORY.0.get(), iid, out);
        }
        if *clsid == resampler::CLSID_RESAMPLER {
            return factory_qi(RESAMPLER_FACTORY.0.get(), iid, out);
        }
        if *clsid == mp4sink::CLSID_MPEG4_SINK_FACTORY {
            return factory_qi(MP4SINK_FACTORY.0.get(), iid, out);
        }
        if *clsid == dshow::CLSID_WG_AVI_SPLITTER {
            return factory_qi(AVI_FACTORY.0.get(), iid, out);
        }
        if *clsid == dshow::CLSID_WG_WAVE_PARSER {
            return factory_qi(WAVE_FACTORY.0.get(), iid, out);
        }
        if *clsid == dshow::CLSID_WG_MPEG1_SPLITTER {
            return factory_qi(MPEG1_FACTORY.0.get(), iid, out);
        }
        if *clsid == mpegdec::CLSID_WG_MPEG_VIDEO_DECODER {
            return factory_qi(MPEGDEC_FACTORY.0.get(), iid, out);
        }
        if *clsid == dsdecode::CLSID_DECODEBIN_PARSER {
            return factory_qi(DECODEBIN_FACTORY.0.get(), iid, out);
        }
        match video_kind(&*clsid) {
            Some(h264::Kind::Hevc) => return factory_qi(HEVC_FACTORY.0.get(), iid, out),
            Some(h264::Kind::Vp9) => return factory_qi(VP9_FACTORY.0.get(), iid, out),
            Some(h264::Kind::Av1) => return factory_qi(AV1_FACTORY.0.get(), iid, out),
            _ => {}
        }
    }
    CLASS_E_CLASSNOTAVAILABLE
}

/// The Windows Media sync reader (IWMSyncReader2 and its companion interfaces): the entry Wine's
/// wmvcore imports from winegstreamer for `WMCreateSyncReader`, and the inner object that
/// `WMCreateReader`'s async reader aggregates (`outer`). vmmate's `winegstreamer.dll` is a
/// forwarder to this export (engine/media/build-forwarders.sh); the reader needs the engine's
/// Windows Media backend (winedmo's ASF demultiplexer and the WMA/WMV decoders).
///
/// # Safety
/// `outer` is null or a live controlling IUnknown; `out` is writable.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn winegstreamer_create_wm_sync_reader(
    outer: *mut c_void,
    out: *mut *mut c_void,
) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }
    // SAFETY: per the contract.
    unsafe {
        *out = std::ptr::null_mut();
        if !native::available() {
            return E_FAIL;
        }
        wmreader::create(outer, out)
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn DllCanUnloadNow() -> HRESULT {
    // Objects hold native decoders and the glue module; stay loaded.
    S_FALSE
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

fn guid_string(g: &GUID) -> String {
    format!("{{{g:?}}}").to_uppercase()
}

unsafe fn set_string(key: HKEY, name: PCWSTR, value: &str) -> windows_core::Result<()> {
    let v = wide(value);
    // SAFETY: v is a NUL-terminated UTF-16 buffer of the size passed.
    let bytes = unsafe { std::slice::from_raw_parts(v.as_ptr() as *const u8, v.len() * 2) };
    unsafe { RegSetValueExW(key, name, None, REG_SZ, Some(bytes)).ok() }
}

unsafe fn register_class(clsid: &GUID, name: &str) -> windows_core::Result<()> {
    let mut path = [0u16; 1024];
    // SAFETY: MODULE was set by DllMain; buffer and length match.
    let n = unsafe { GetModuleFileNameW(Some(MODULE), &mut path) } as usize;
    if n == 0 || n >= path.len() {
        return Err(E_FAIL.into());
    }
    let path = String::from_utf16_lossy(&path[..n]);
    let sub = wide(&format!(
        "{CLASSES_CLSID}\\{}\\InprocServer32",
        guid_string(clsid)
    ));
    let mut key = HKEY::default();
    // SAFETY: plain registry calls with owned buffers; the key is closed below.
    unsafe {
        RegCreateKeyExW(
            CLASSES_ROOT,
            PCWSTR(sub.as_ptr()),
            None,
            None,
            REG_OPTION_NON_VOLATILE,
            ACCESS,
            None,
            &mut key,
            None,
        )
        .ok()?;
        let r = set_string(key, PCWSTR::null(), &path)
            .and_then(|()| set_string(key, w!("ThreadingModel"), "Both"));
        let _ = RegCloseKey(key);
        r?;
        let parent = wide(&format!("{CLASSES_CLSID}\\{}", guid_string(clsid)));
        let mut pkey = HKEY::default();
        RegCreateKeyExW(
            CLASSES_ROOT,
            PCWSTR(parent.as_ptr()),
            None,
            None,
            REG_OPTION_NON_VOLATILE,
            ACCESS,
            None,
            &mut pkey,
            None,
        )
        .ok()?;
        let r = set_string(pkey, PCWSTR::null(), name);
        let _ = RegCloseKey(pkey);
        r
    }
}

/// Where class registrations go. The 32-bit DLL only runs under 64-bit Wine (WoW64) and writes
/// the 32-bit view's own key: Wine's 32-bit regsvr32 wrote multi-component paths under
/// HKCR\\CLSID into the 64-bit view even with KEY_WOW64_32KEY (2026-10-18), which pointed x86-64
/// processes at the 32-bit DLL.
#[cfg(target_arch = "x86")]
const CLASSES_ROOT: HKEY = windows::Win32::System::Registry::HKEY_LOCAL_MACHINE;
#[cfg(target_arch = "x86")]
const CLASSES_CLSID: &str = "Software\\Classes\\Wow6432Node\\CLSID";
#[cfg(not(target_arch = "x86"))]
const CLASSES_ROOT: HKEY = windows::Win32::System::Registry::HKEY_CLASSES_ROOT;
#[cfg(not(target_arch = "x86"))]
const CLASSES_CLSID: &str = "CLSID";
const ACCESS: REG_SAM_FLAGS = KEY_WRITE;

/// Registers the COM classes and their Media Foundation transform entries (MFTEnum/MFTGetInfo).
#[unsafe(no_mangle)]
pub extern "system" fn DllRegisterServer() -> HRESULT {
    for (clsid, name) in CLASSES {
        // SAFETY: registry and MFTRegister calls with valid arguments.
        if let Err(e) = unsafe { register_class(clsid, name) } {
            return e.code();
        }
    }
    let input = [
        MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: MFVideoFormat_H264,
        },
        MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: MFVideoFormat_H264_ES,
        },
    ];
    let output: Vec<MFT_REGISTER_TYPE_INFO> = types::H264_OUTPUTS
        .iter()
        .map(|(s, _)| MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: *s,
        })
        .collect();
    let name = wide(CLASSES[0].1);
    // SAFETY: type arrays and the name outlive the call.
    let r = unsafe {
        MFTRegister(
            CLSID_MSH264DecoderMFT,
            MFT_CATEGORY_VIDEO_DECODER,
            PCWSTR(name.as_ptr()),
            0,
            Some(&input),
            Some(&output),
            None::<&IMFAttributes>,
        )
    };
    if let Err(e) = r {
        return e.code();
    }
    let video = |l: &[GUID]| -> Vec<MFT_REGISTER_TYPE_INFO> {
        l.iter()
            .map(|s| MFT_REGISTER_TYPE_INFO {
                guidMajorType: MFMediaType_Video,
                guidSubtype: *s,
            })
            .collect()
    };
    let audio = |l: &[GUID]| -> Vec<MFT_REGISTER_TYPE_INFO> {
        l.iter()
            .map(|s| MFT_REGISTER_TYPE_INFO {
                guidMajorType: MFMediaType_Audio,
                guidSubtype: *s,
            })
            .collect()
    };
    // The colour converter registers D3D-format RGB8 where it enumerates DirectShow's.
    let mut cc = vproc::CC_INPUTS.to_vec();
    cc[12] = MFVideoFormat_RGB8;
    let mut vp_in = vproc::VP_REGISTERED.to_vec();
    vp_in.push(MFVideoFormat_420O);
    let more = [
        (
            CLSID_MSAACDecMFT,
            MFT_CATEGORY_AUDIO_DECODER,
            1,
            audio(&aac::INPUTS),
            audio(&aac::OUTPUTS),
        ),
        (
            vproc::CLSID_COLOR_CONVERT_DMO,
            MFT_CATEGORY_VIDEO_EFFECT,
            2,
            video(&cc),
            video(&cc[..16]),
        ),
        (
            CLSID_VideoProcessorMFT,
            MFT_CATEGORY_VIDEO_PROCESSOR,
            3,
            video(&vp_in),
            video(&vproc::VP_REGISTERED),
        ),
        (
            CLSID_MSH264EncoderMFT,
            MFT_CATEGORY_VIDEO_ENCODER,
            4,
            video(&h264enc::INPUTS.map(|(g, _)| g)),
            video(&h264enc::OUTPUTS),
        ),
        (
            wmtypes::CLSID_WMA_DECODER,
            MFT_CATEGORY_AUDIO_DECODER,
            5,
            audio(&wmtypes::WMA_INPUTS),
            audio(&wmtypes::WMA_MFT_OUTPUTS),
        ),
        (
            wmtypes::CLSID_WMV_DECODER,
            MFT_CATEGORY_VIDEO_DECODER,
            6,
            video(&wmtypes::WMV_MFT_REGISTERED),
            video(&wmtypes::WMV_MFT_REGISTERED_OUT),
        ),
        (
            resampler::CLSID_RESAMPLER,
            MFT_CATEGORY_AUDIO_EFFECT,
            7,
            audio(&[MFAudioFormat_PCM, MFAudioFormat_Float]),
            audio(&[MFAudioFormat_PCM, MFAudioFormat_Float]),
        ),
        (
            CLSID_MSH265DecoderMFT,
            MFT_CATEGORY_VIDEO_DECODER,
            13,
            video(h264::Kind::Hevc.inputs()),
            output.clone(),
        ),
        (
            CLSID_MSVPxDecoder,
            MFT_CATEGORY_VIDEO_DECODER,
            14,
            video(h264::Kind::Vp9.inputs()),
            output.clone(),
        ),
        (
            h264::CLSID_VMMATE_AV1_DECODER,
            MFT_CATEGORY_VIDEO_DECODER,
            15,
            video(h264::Kind::Av1.inputs()),
            output.clone(),
        ),
        (
            aac::CLSID_MS_OPUS_DECODER,
            MFT_CATEGORY_AUDIO_DECODER,
            16,
            audio(&aac::OPUS_INPUTS),
            audio(&aac::OUTPUTS),
        ),
        (
            aac::CLSID_VMMATE_VORBIS_DECODER,
            MFT_CATEGORY_AUDIO_DECODER,
            17,
            audio(&aac::VORBIS_INPUTS),
            audio(&aac::OUTPUTS),
        ),
    ];
    let mut more: Vec<_> = more
        .into_iter()
        .map(|(clsid, category, name, input, output)| {
            (clsid, category, CLASSES[name].1, input, output)
        })
        .collect();
    if crate::gaps() {
        for (clsid, name) in GAP_CLASSES {
            // SAFETY: registry calls with valid arguments.
            if let Err(e) = unsafe { register_class(clsid, name) } {
                return e.code();
            }
        }
        more.push((
            wmtypes::CLSID_MPEG4_DECODER_MFT,
            MFT_CATEGORY_VIDEO_DECODER,
            GAP_CLASSES[0].1,
            video(&wmtypes::MPEG4_INPUTS),
            video(&wmtypes::MPEG4_MFT_OUTPUTS),
        ));
    } else {
        // registered with the switch off: a prefix registered with it on loses the classes again
        for (clsid, _) in GAP_CLASSES {
            unregister_class(clsid);
        }
    }
    for (clsid, category, name, input, output) in more {
        let name = wide(name);
        // SAFETY: type arrays and the name outlive the call.
        let r = unsafe {
            MFTRegister(
                clsid,
                category,
                PCWSTR(name.as_ptr()),
                0,
                Some(&input),
                Some(&output),
                None::<&IMFAttributes>,
            )
        };
        if let Err(e) = r {
            return e.code();
        }
    }
    register_dmos()
}

/// The Windows Media decoders' DirectX Media Object registrations (DMOEnum, DMOGetTypes).
fn register_dmos() -> HRESULT {
    use windows::Win32::Media::DxMediaObjects::{
        DMO_PARTIAL_MEDIATYPE, DMOCATEGORY_AUDIO_DECODER, DMOCATEGORY_VIDEO_DECODER, DMORegister,
    };
    let partial = |major: GUID, l: &[GUID]| -> Vec<DMO_PARTIAL_MEDIATYPE> {
        l.iter()
            .map(|s| DMO_PARTIAL_MEDIATYPE {
                r#type: major,
                subtype: *s,
            })
            .collect()
    };
    let mut dmos = vec![
        (
            wmtypes::CLSID_WMA_DECODER,
            "WMAudio Decoder DMO",
            DMOCATEGORY_AUDIO_DECODER,
            partial(MEDIATYPE_Audio, &wmtypes::WMA_INPUTS),
            partial(
                MEDIATYPE_Audio,
                &[MEDIASUBTYPE_PCM, MEDIASUBTYPE_IEEE_FLOAT],
            ),
        ),
        (
            wmtypes::CLSID_WMV_DECODER,
            "WMVideo Decoder DMO",
            DMOCATEGORY_VIDEO_DECODER,
            partial(MEDIATYPE_Video, &wmtypes::WMV_DMO_REGISTERED),
            partial(MEDIATYPE_Video, &wmtypes::WMV_DMO_REGISTERED_OUT),
        ),
        (
            resampler::CLSID_RESAMPLER,
            "Resampler DMO",
            windows::Win32::Media::DxMediaObjects::DMOCATEGORY_AUDIO_EFFECT,
            partial(
                MEDIATYPE_Audio,
                &[MEDIASUBTYPE_PCM, MEDIASUBTYPE_IEEE_FLOAT],
            ),
            partial(
                MEDIATYPE_Audio,
                &[MEDIASUBTYPE_PCM, MEDIASUBTYPE_IEEE_FLOAT],
            ),
        ),
    ];
    if crate::gaps() {
        dmos.push((
            wmtypes::CLSID_MPEG4_DECODER_DMO,
            GAP_CLASSES[1].1,
            DMOCATEGORY_VIDEO_DECODER,
            partial(MEDIATYPE_Video, &wmtypes::MPEG4_INPUTS),
            partial(MEDIATYPE_Video, &wmtypes::WMV_DMO_REGISTERED_OUT),
        ));
    }
    for (clsid, name, category, input, output) in dmos {
        let name = wide(name);
        // SAFETY: type arrays and the name outlive the call.
        let r = unsafe {
            DMORegister(
                PCWSTR(name.as_ptr()),
                &clsid,
                &category,
                0,
                input.len() as u32,
                input.as_ptr(),
                output.len() as u32,
                output.as_ptr(),
            )
        };
        if let Err(e) = r {
            return e.code();
        }
    }
    S_OK
}

#[unsafe(no_mangle)]
pub extern "system" fn DllUnregisterServer() -> HRESULT {
    for (clsid, _) in CLASSES.iter().chain(GAP_CLASSES) {
        unregister_class(clsid);
    }
    S_OK
}

/// Removes a class: its registry key, its MFT entry and its DMO entry (each only if present).
fn unregister_class(clsid: &GUID) {
    use windows::Win32::Media::DxMediaObjects::{
        DMOCATEGORY_AUDIO_DECODER, DMOCATEGORY_AUDIO_EFFECT, DMOCATEGORY_VIDEO_DECODER,
        DMOUnregister,
    };
    let sub = wide(&format!("{CLASSES_CLSID}\\{}", guid_string(clsid)));
    let dmo_category = [
        (wmtypes::CLSID_WMA_DECODER, DMOCATEGORY_AUDIO_DECODER),
        (wmtypes::CLSID_WMV_DECODER, DMOCATEGORY_VIDEO_DECODER),
        (resampler::CLSID_RESAMPLER, DMOCATEGORY_AUDIO_EFFECT),
        (wmtypes::CLSID_MPEG4_DECODER_DMO, DMOCATEGORY_VIDEO_DECODER),
    ]
    .into_iter()
    .find(|(c, _)| c == clsid);
    // SAFETY: plain registry/MF/DMO calls with valid arguments.
    unsafe {
        let _ = RegDeleteTreeW(CLASSES_ROOT, PCWSTR(sub.as_ptr()));
        let _ = MFTUnregister(*clsid);
        if let Some((_, category)) = dmo_category {
            let _ = DMOUnregister(clsid, &category);
        }
    }
}

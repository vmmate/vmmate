//! The Win32 and WinRT ABI this DLL uses, declared by hand (no windows-rs: the WinRT interfaces
//! implemented here are `exclusiveto` ones that windows-rs does not offer for implementation).

#![allow(non_snake_case, reason = "Win32 names")]
#![allow(clippy::upper_case_acronyms, reason = "Win32 names")]

use std::ffi::c_void;
use std::sync::OnceLock;

pub type HRESULT = i32;
pub type HWND = *mut c_void;

pub const S_OK: HRESULT = 0;
pub const S_FALSE: HRESULT = 1;
pub const E_NOTIMPL: HRESULT = 0x8000_4001_u32 as i32;
pub const E_NOINTERFACE: HRESULT = 0x8000_4002_u32 as i32;
pub const E_POINTER: HRESULT = 0x8000_4003_u32 as i32;
pub const E_FAIL: HRESULT = 0x8000_4005_u32 as i32;
pub const E_INVALIDARG: HRESULT = 0x8007_0057_u32 as i32;
pub const RO_E_CLOSED: HRESULT = 0x8000_0013_u32 as i32;
pub const REGDB_E_CLASSNOTREG: HRESULT = 0x8004_0154_u32 as i32;
/// DCOMPOSITION_ERROR_WINDOW_ALREADY_COMPOSED.
pub const E_WINDOW_ALREADY_COMPOSED: HRESULT = 0x8898_0800_u32 as i32;

#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct GUID {
    pub d1: u32,
    pub d2: u16,
    pub d3: u16,
    pub d4: [u8; 8],
}

impl GUID {
    pub const fn from_u128(v: u128) -> Self {
        Self {
            d1: (v >> 96) as u32,
            d2: (v >> 80) as u16,
            d3: (v >> 64) as u16,
            d4: (v as u64).to_be_bytes(),
        }
    }
}

macro_rules! iids {
    ($($name:ident = $v:literal;)*) => { $(pub const $name: GUID = GUID::from_u128($v);)* };
}

iids! {
    IID_IUNKNOWN = 0x00000000_0000_0000_c000_000000000046;
    IID_IINSPECTABLE = 0xaf86e2e0_b12d_4c6a_9c5a_d7aa65101e90;
    IID_IAGILEOBJECT = 0x94ea2b94_e9cc_49e0_c0ff_ee64ca8f5b90;
    IID_IACTIVATIONFACTORY = 0x00000035_0000_0000_c000_000000000046;
    IID_ICLOSABLE = 0x30d5a829_7fa4_4026_83bb_d75bae4ea99e;
    IID_ICOMPOSITORCONTROLLER = 0x2d75f35a_70a7_4395_ba2d_cef0b18399f9;
    IID_ICOMPOSITOR = 0xb403ca50_7f8c_4e83_985f_cc45060036d8;
    IID_ICOMPOSITORINTEROP = 0x25297d5c_3ad4_4c9c_b5cf_e36a38512330;
    IID_ICOMPOSITORDESKTOPINTEROP = 0x29e691fa_4567_4dca_b319_d0f207eb6807;
    IID_ICOMPOSITIONOBJECT = 0xbcb4ad45_7609_4550_934f_16002a68fded;
    IID_IVISUAL = 0x117e202d_a859_4c89_873b_c2aa566788e3;
    IID_ICONTAINERVISUAL = 0x02f6bc74_ed20_4773_afe6_d49b4a93db32;
    IID_ISPRITEVISUAL = 0x08e05581_1ad1_4f97_9757_402d76e4233b;
    IID_IVISUALCOLLECTION = 0x8b745505_fd3e_4a98_84a8_e949468c6bcb;
    IID_ICOMPOSITIONBRUSH = 0xab0d7608_30c0_40e9_b568_b60a6bd1fb46;
    IID_ICOMPOSITIONCOLORBRUSH = 0x2b264c5e_bf35_4831_8642_cf70c20fff2f;
    IID_ICOMPOSITIONSURFACEBRUSH = 0xad016d79_1e4c_4c0d_9c29_83338c87c162;
    IID_ICOMPOSITIONSURFACE = 0x1527540d_42c7_47a6_a408_668f79a90dfb;
    IID_ICOMPOSITIONTARGET = 0xa1bea8ba_d726_4663_8129_6b5e7927ffa6;
    IID_IDESKTOPWINDOWTARGET = 0x6329d6ca_3366_490e_9db3_25312929ac51;
    IID_IDXGISWAPCHAIN1 = 0x790a45f7_0d42_4876_983a_0a55cfe6f4aa;
    // DirectComposition v1 (IDCompositionDevice, IDCompositionTarget, IDCompositionVisual)
    IID_IDCOMPOSITIONDEVICE = 0xc37ea93a_e7aa_450d_b16f_9746cb0407f3;
    IID_IDCOMPOSITIONTARGET = 0xeacdd04c_117e_4e17_88f4_d1b12b0e3d89;
    IID_IDCOMPOSITIONVISUAL = 0x4d93059d_097b_4651_9a60_f0f25116e2f3;
    // IID_IVMMCOMPOSITIONSWAPCHAIN: Wine dxgi (lane patch 0005), composition swap chains
    IID_IVMMCOMPOSITIONSWAPCHAIN = 0x6f1e3a4c_2b0d_4c71_9a55_7d1e0c3b9a01;
}

pub type WndProc = unsafe extern "system" fn(HWND, u32, usize, isize) -> isize;

#[repr(C)]
pub struct WNDCLASSEXW {
    pub cbSize: u32,
    pub style: u32,
    pub lpfnWndProc: Option<WndProc>,
    pub cbClsExtra: i32,
    pub cbWndExtra: i32,
    pub hInstance: *mut c_void,
    pub hIcon: *mut c_void,
    pub hCursor: *mut c_void,
    pub hbrBackground: *mut c_void,
    pub lpszMenuName: *const u16,
    pub lpszClassName: *const u16,
    pub hIconSm: *mut c_void,
}

pub const HWND_MESSAGE: HWND = -3isize as HWND;
pub const WM_APP: u32 = 0x8000;
pub const WM_NCDESTROY: u32 = 0x0082;
pub const GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS: u32 = 4;
pub const GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT: u32 = 2;

#[link(name = "user32")]
unsafe extern "system" {
    pub fn RegisterClassExW(c: *const WNDCLASSEXW) -> u16;
    pub fn CreateWindowExW(
        ex: u32,
        class: *const u16,
        name: *const u16,
        style: u32,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        parent: HWND,
        menu: *mut c_void,
        inst: *mut c_void,
        param: *mut c_void,
    ) -> HWND;
    pub fn DefWindowProcW(h: HWND, m: u32, w: usize, l: isize) -> isize;
    pub fn PostMessageW(h: HWND, m: u32, w: usize, l: isize) -> i32;
    pub fn IsWindow(h: HWND) -> i32;
    pub fn GetWindowThreadProcessId(h: HWND, pid: *mut u32) -> u32;
}

#[link(name = "kernel32")]
unsafe extern "system" {
    pub fn GetCurrentThreadId() -> u32;
    pub fn GetCurrentProcessId() -> u32;
    pub fn GetModuleHandleExW(flags: u32, name: *const u16, out: *mut *mut c_void) -> i32;
    pub fn LoadLibraryW(name: *const u16) -> *mut c_void;
    pub fn GetProcAddress(m: *mut c_void, name: *const u8) -> *mut c_void;
}

type CreateString = unsafe extern "system" fn(*const u16, u32, *mut *mut c_void) -> HRESULT;
type RawBuffer = unsafe extern "system" fn(*mut c_void, *mut u32) -> *const u16;

/// combase's string entry points, loaded on first use (combase is loaded in every process that
/// reaches a WinRT class; this DLL does not import it).
pub struct Combase {
    pub create_string: CreateString,
    pub raw_buffer: RawBuffer,
}

pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// `name`'s export of the module `dll`, loaded if it is not.
///
/// # Safety
/// `T` is the export's function pointer type.
pub unsafe fn proc<T: Copy>(dll: &str, name: &std::ffi::CStr) -> Option<T> {
    const { assert!(std::mem::size_of::<T>() == std::mem::size_of::<usize>()) };
    let w = wide(dll);
    // SAFETY: w is NUL-terminated; LoadLibraryW/GetProcAddress take valid strings.
    let p = unsafe {
        let m = LoadLibraryW(w.as_ptr());
        if m.is_null() {
            return None;
        }
        GetProcAddress(m, name.as_ptr().cast())
    };
    // SAFETY: a non-null export of the type the caller states (size checked above).
    (!p.is_null()).then(|| unsafe { std::mem::transmute_copy::<*mut c_void, T>(&p) })
}

pub fn combase() -> Option<&'static Combase> {
    static C: OnceLock<Option<Combase>> = OnceLock::new();
    C.get_or_init(|| {
        // SAFETY: each type is the documented signature of the export.
        unsafe {
            Some(Combase {
                create_string: proc("combase.dll", c"WindowsCreateString")?,
                raw_buffer: proc("combase.dll", c"WindowsGetStringRawBuffer")?,
            })
        }
    })
    .as_ref()
}

/// Whether `VMMATE_DCOMP_TRACE` (or a `dcomp` channel in WINEDEBUG, what a launch's `trace`
/// sets) asks for a line per composition event on stderr.
pub fn tracing() -> bool {
    static T: OnceLock<bool> = OnceLock::new();
    *T.get_or_init(|| {
        std::env::var_os("VMMATE_DCOMP_TRACE").is_some_and(|v| v != "0")
            || std::env::var("WINEDEBUG").is_ok_and(|v| v.contains("dcomp"))
    })
}

pub fn thread_id() -> u32 {
    // SAFETY: GetCurrentThreadId has no preconditions.
    unsafe { GetCurrentThreadId() }
}

macro_rules! trace {
    ($($a:tt)*) => {
        if $crate::sys::tracing() {
            let tid = $crate::sys::thread_id();
            eprintln!("vmmate-dcomp[{tid:04x}]: {}", format!($($a)*));
        }
    };
}
pub(crate) use trace;

//! The Win32 and WinRT ABI this DLL uses, declared by hand (no windows-rs: the WinRT
//! interfaces implemented here are `exclusiveto` ones that windows-rs does not offer for
//! implementation).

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
pub const E_OUTOFMEMORY: HRESULT = 0x8007_000e_u32 as i32;
pub const E_INVALIDARG: HRESULT = 0x8007_0057_u32 as i32;
pub const E_ILLEGAL_METHOD_CALL: HRESULT = 0x8000_000e_u32 as i32;
pub const E_ILLEGAL_DELEGATE_ASSIGNMENT: HRESULT = 0x8000_0018_u32 as i32;
pub const RPC_E_WRONG_THREAD: HRESULT = 0x8001_010e_u32 as i32;
pub const REGDB_E_CLASSNOTREG: HRESULT = 0x8004_0154_u32 as i32;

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

pub const IID_IUNKNOWN: GUID = GUID::from_u128(0x00000000_0000_0000_c000_000000000046);
pub const IID_IINSPECTABLE: GUID = GUID::from_u128(0xaf86e2e0_b12d_4c6a_9c5a_d7aa65101e90);
pub const IID_IAGILEOBJECT: GUID = GUID::from_u128(0x94ea2b94_e9cc_49e0_c0ff_ee64ca8f5b90);
pub const IID_IACTIVATIONFACTORY: GUID = GUID::from_u128(0x00000035_0000_0000_c000_000000000046);
pub const IID_IDISPATCHERQUEUE: GUID = GUID::from_u128(0x603e88e4_a338_4ffe_a457_a5cfb9ceb899);
pub const IID_IDISPATCHERQUEUE2: GUID = GUID::from_u128(0xc822c647_30ef_506e_bd1e_a647ae6675ff);
pub const IID_IDISPATCHERQUEUECONTROLLER: GUID =
    GUID::from_u128(0x22f34e66_50db_4e36_a98d_61c01b384d20);
pub const IID_IDISPATCHERQUEUECONTROLLERSTATICS: GUID =
    GUID::from_u128(0x0a6c98e0_5198_49a2_a313_3f70d1f13c27);
pub const IID_IDISPATCHERQUEUESTATICS: GUID =
    GUID::from_u128(0xa96d83d7_9371_4517_9245_d0824ac12c74);
pub const IID_IDISPATCHERQUEUETIMER: GUID = GUID::from_u128(0x5feabb1d_a31c_4727_b1ac_37454649d56a);
pub const IID_ISHUTDOWNSTARTINGEVENTARGS: GUID =
    GUID::from_u128(0xc4724c4c_ff97_40c0_a226_cc0aaa545e89);
pub const IID_IDEFERRAL: GUID = GUID::from_u128(0xd6269732_3b7f_46a7_b40b_4fdca2a2c693);
pub const IID_ICLOSABLE: GUID = GUID::from_u128(0x30d5a829_7fa4_4026_83bb_d75bae4ea99e);
pub const IID_IASYNCACTION: GUID = GUID::from_u128(0x5a648006_843a_4da9_865b_9d26e5dfad7b);
pub const IID_IASYNCINFO: GUID = GUID::from_u128(0x00000036_0000_0000_c000_000000000046);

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

#[repr(C)]
pub struct MSG {
    pub hwnd: HWND,
    pub message: u32,
    pub wParam: usize,
    pub lParam: isize,
    pub time: u32,
    pub pt: [i32; 2],
    pub lPrivate: u32,
}

pub const HWND_MESSAGE: HWND = -3isize as HWND;
pub const GWLP_USERDATA: i32 = -21;
pub const WM_NCDESTROY: u32 = 0x0082;
pub const WM_TIMER: u32 = 0x0113;
pub const WM_APP: u32 = 0x8000;
pub const GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS: u32 = 4;
pub const GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT: u32 = 2;
pub const COINIT_APARTMENTTHREADED: u32 = 2;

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
    pub fn DestroyWindow(h: HWND) -> i32;
    pub fn PostMessageW(h: HWND, m: u32, w: usize, l: isize) -> i32;
    pub fn SetTimer(h: HWND, id: usize, ms: u32, f: *const c_void) -> usize;
    pub fn KillTimer(h: HWND, id: usize) -> i32;
    pub fn GetMessageW(m: *mut MSG, h: HWND, min: u32, max: u32) -> i32;
    pub fn TranslateMessage(m: *const MSG) -> i32;
    pub fn DispatchMessageW(m: *const MSG) -> isize;
    pub fn SetWindowLongPtrW(h: HWND, i: i32, v: isize) -> isize;
    pub fn GetWindowLongPtrW(h: HWND, i: i32) -> isize;
    pub fn PostQuitMessage(code: i32);
}

#[link(name = "kernel32")]
unsafe extern "system" {
    pub fn GetCurrentThreadId() -> u32;
    pub fn GetModuleHandleExW(flags: u32, name: *const u16, out: *mut *mut c_void) -> i32;
    pub fn LoadLibraryW(name: *const u16) -> *mut c_void;
    pub fn GetProcAddress(m: *mut c_void, name: *const u8) -> *mut c_void;
    pub fn TrySubmitThreadpoolCallback(
        f: unsafe extern "system" fn(*mut c_void, *mut c_void),
        ctx: *mut c_void,
        env: *const c_void,
    ) -> i32;
    pub fn FreeLibraryWhenCallbackReturns(inst: *mut c_void, m: *mut c_void);
    pub fn FreeLibrary(m: *mut c_void) -> i32;
}

type CreateString = unsafe extern "system" fn(*const u16, u32, *mut *mut c_void) -> HRESULT;
type RawBuffer = unsafe extern "system" fn(*mut c_void, *mut u32) -> *const u16;
type CoInit = unsafe extern "system" fn(*mut c_void, u32) -> HRESULT;
type CoUninit = unsafe extern "system" fn();

/// combase's string and apartment entry points, loaded on first use (combase is loaded in
/// every process that reaches a WinRT class; this DLL does not import it, so loading
/// coremessaging alone pulls nothing in).
pub struct Combase {
    pub create_string: CreateString,
    pub raw_buffer: RawBuffer,
    pub co_init: CoInit,
    pub co_uninit: CoUninit,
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
                co_init: proc("combase.dll", c"CoInitializeEx")?,
                co_uninit: proc("combase.dll", c"CoUninitialize")?,
            })
        }
    })
    .as_ref()
}

/// Whether `VMMATE_COREMSG_TRACE` (or a `coremsg` channel in WINEDEBUG, what a launch's `trace`
/// sets) asks for a line per queue event on stderr.
pub fn tracing() -> bool {
    static T: OnceLock<bool> = OnceLock::new();
    *T.get_or_init(|| {
        std::env::var_os("VMMATE_COREMSG_TRACE").is_some_and(|v| v != "0")
            || std::env::var("WINEDEBUG").is_ok_and(|v| v.contains("coremsg"))
    })
}

macro_rules! trace {
    ($($a:tt)*) => {
        if $crate::sys::tracing() {
            // SAFETY: GetCurrentThreadId has no preconditions.
            let tid = unsafe { $crate::sys::GetCurrentThreadId() };
            eprintln!("vmmate-coremsg[{tid:04x}]: {}", format!($($a)*));
        }
    };
}
pub(crate) use trace;

#[link(name = "ntdll")]
unsafe extern "system" {
    /// Non-zero while the process is exiting (DLL_PROCESS_DETACH).
    pub fn RtlDllShutdownInProgress() -> u8;
}

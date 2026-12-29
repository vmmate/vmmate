//! The Win32 ABI and the Windows Animation Manager's identifiers, declared by hand.

#![allow(non_snake_case, reason = "Win32 names")]
#![allow(clippy::upper_case_acronyms, reason = "Win32 names")]

use std::ffi::c_void;
use std::sync::OnceLock;

pub type HRESULT = i32;

pub const S_OK: HRESULT = 0;
pub const S_FALSE: HRESULT = 1;
pub const E_NOINTERFACE: HRESULT = 0x8000_4002_u32 as i32;
pub const E_POINTER: HRESULT = 0x8000_4003_u32 as i32;
pub const E_INVALIDARG: HRESULT = 0x8007_0057_u32 as i32;
pub const CLASS_E_NOAGGREGATION: HRESULT = 0x8004_0110_u32 as i32;
pub const CLASS_E_CLASSNOTAVAILABLE: HRESULT = 0x8004_0111_u32 as i32;
/// A call back into a manager from app code it runs while it holds its state (an interpolator).
pub const UI_E_ILLEGAL_REENTRANCY: HRESULT = 0x802A_0003_u32 as i32;
pub const UI_E_OBJECT_SEALED: HRESULT = 0x802A_0004_u32 as i32;
pub const UI_E_VALUE_NOT_SET: HRESULT = 0x802A_0005_u32 as i32;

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

impl std::fmt::Display for GUID {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let d = self.d4;
        write!(
            f,
            "{{{:08x}-{:04x}-{:04x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}}}",
            self.d1, self.d2, self.d3, d[0], d[1], d[2], d[3], d[4], d[5], d[6], d[7]
        )
    }
}

pub const IID_IUNKNOWN: GUID = GUID::from_u128(0x00000000_0000_0000_c000_000000000046);
pub const IID_ICLASSFACTORY: GUID = GUID::from_u128(0x00000001_0000_0000_c000_000000000046);
pub const IID_IAGILEOBJECT: GUID = GUID::from_u128(0x94ea2b94_e9cc_49e0_c0ff_ee64ca8f5b90);

pub const IID_IUIANIMATIONMANAGER: GUID = GUID::from_u128(0x9169896c_ac8d_4e7d_94e5_67fa4dc2f2e8);
pub const IID_IUIANIMATIONVARIABLE: GUID = GUID::from_u128(0x8ceeb155_2849_4ce5_9448_91ff70e1e4d9);
pub const IID_IUIANIMATIONSTORYBOARD: GUID =
    GUID::from_u128(0xa8ff128f_9bf9_4af1_9e67_e5e410defb84);
pub const IID_IUIANIMATIONTRANSITION: GUID =
    GUID::from_u128(0xdc6ce252_f731_41cf_b610_614b6ca049ad);
pub const IID_IUIANIMATIONTIMER: GUID = GUID::from_u128(0x6b0efad1_a053_41d6_9085_33a689144665);
pub const IID_IUIANIMATIONTIMERUPDATEHANDLER: GUID =
    GUID::from_u128(0x195509b7_5d5e_4e3e_b278_ee3759b367ad);
pub const IID_IUIANIMATIONTIMERCLIENTEVENTHANDLER: GUID =
    GUID::from_u128(0xbedb4db6_94fa_4bfb_a47f_ef2d9e408c25);
pub const IID_IUIANIMATIONTRANSITIONLIBRARY: GUID =
    GUID::from_u128(0xca5a14b1_d24f_48b8_8fe4_c78169ba954e);
pub const IID_IUIANIMATIONTRANSITIONFACTORY: GUID =
    GUID::from_u128(0xfcd91e03_3e3b_45ad_bbb1_6dfc8153743d);

pub const CLSID_UIANIMATIONMANAGER: GUID = GUID::from_u128(0x4c1fc63a_695c_47e8_a339_1a194be3d0b8);
pub const CLSID_UIANIMATIONTIMER: GUID = GUID::from_u128(0xbfcd4a0c_06b6_4384_b768_0daa792c380e);
pub const CLSID_UIANIMATIONTRANSITIONLIBRARY: GUID =
    GUID::from_u128(0x1d6322ad_aa85_4ef5_a828_86d71067d145);
pub const CLSID_UIANIMATIONTRANSITIONFACTORY: GUID =
    GUID::from_u128(0x8a9b1cdd_fcd7_419c_8b44_42fd17db1887);

pub const COINIT_MULTITHREADED: u32 = 0;

#[link(name = "kernel32")]
unsafe extern "system" {
    pub fn GetCurrentThreadId() -> u32;
    pub fn LoadLibraryW(name: *const u16) -> *mut c_void;
    pub fn GetProcAddress(m: *mut c_void, name: *const u8) -> *mut c_void;
    pub fn QueryPerformanceCounter(v: *mut i64) -> i32;
    pub fn QueryPerformanceFrequency(v: *mut i64) -> i32;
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

/// Seconds on the performance counter (IUIAnimationTimer::GetTime's clock).
pub fn seconds() -> f64 {
    static FREQ: OnceLock<f64> = OnceLock::new();
    let f = *FREQ.get_or_init(|| {
        let mut f = 0i64;
        // SAFETY: f is writable.
        unsafe { QueryPerformanceFrequency(&mut f) };
        if f > 0 { f as f64 } else { 1e7 }
    });
    let mut c = 0i64;
    // SAFETY: c is writable.
    unsafe { QueryPerformanceCounter(&mut c) };
    c as f64 / f
}

type CoInit = unsafe extern "system" fn(*mut c_void, u32) -> HRESULT;

/// CoInitializeEx(MTA) on the calling thread (the timer's frame thread), if combase is there.
pub fn com_init_mta() {
    // SAFETY: CoInitializeEx's documented signature.
    if let Some(f) = unsafe { proc::<CoInit>("combase.dll", c"CoInitializeEx") } {
        // SAFETY: a reserved null and a valid apartment flag.
        unsafe { f(std::ptr::null_mut(), COINIT_MULTITHREADED) };
    }
}

/// Whether `VMMATE_UIANIM_TRACE` (or a `uianim` channel in WINEDEBUG, what a launch's `trace`
/// sets) asks for a line per animation event on stderr.
pub fn tracing() -> bool {
    static T: OnceLock<bool> = OnceLock::new();
    *T.get_or_init(|| {
        std::env::var_os("VMMATE_UIANIM_TRACE").is_some_and(|v| v != "0")
            || std::env::var("WINEDEBUG").is_ok_and(|v| v.contains("uianim"))
    })
}

macro_rules! trace {
    ($($a:tt)*) => {
        if $crate::sys::tracing() {
            // SAFETY: GetCurrentThreadId has no preconditions.
            let tid = unsafe { $crate::sys::GetCurrentThreadId() };
            eprintln!("vmmate-uianim[{tid:04x}]: {}", format!($($a)*));
        }
    };
}
pub(crate) use trace;

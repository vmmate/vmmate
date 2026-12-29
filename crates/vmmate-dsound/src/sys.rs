// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-dsound/LICENSE)
//! Windows bindings: kernel32/ole32 imports, GUIDs, and the foreign interfaces dsound uses
//! (mmdevapi's enumerator, device, property store, IAudioClient, IAudioRenderClient,
//! IAudioStreamVolume; the DMO IMediaObject/IMediaObjectInPlace of buffer effects).

#![allow(clippy::upper_case_acronyms, reason = "Windows type names")]

use std::ffi::c_void;

pub type HRESULT = i32;
pub type HANDLE = *mut c_void;
pub type BOOL = i32;

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct GUID {
    pub d1: u32,
    pub d2: u16,
    pub d3: u16,
    pub d4: [u8; 8],
}

impl GUID {
    #[must_use]
    pub const fn new(d1: u32, d2: u16, d3: u16, d4: [u8; 8]) -> GUID {
        GUID { d1, d2, d3, d4 }
    }
}

pub const GUID_NULL: GUID = GUID::new(0, 0, 0, [0; 8]);
pub const IID_IUNKNOWN: GUID = GUID::new(0, 0, 0, [0xc0, 0, 0, 0, 0, 0, 0, 0x46]);
pub const IID_ICLASSFACTORY: GUID = GUID::new(1, 0, 0, [0xc0, 0, 0, 0, 0, 0, 0, 0x46]);
pub const CLSID_DIRECTSOUND: GUID = GUID::new(
    0x47d4d946,
    0x62e8,
    0x11cf,
    [0x93, 0xbc, 0x44, 0x45, 0x53, 0x54, 0, 0],
);
pub const CLSID_DIRECTSOUND8: GUID = GUID::new(
    0x3901cc3f,
    0x84b5,
    0x4fa4,
    [0xba, 0x35, 0xaa, 0x81, 0x72, 0xb8, 0xa0, 0x9b],
);
const DS_TAIL: [u8; 8] = [0xA5, 0x21, 0x00, 0x20, 0xAF, 0x0B, 0xE5, 0x60];
pub const IID_IDIRECTSOUND: GUID = GUID::new(0x279AFA83, 0x4981, 0x11CE, DS_TAIL);
pub const IID_IDIRECTSOUND8: GUID = GUID::new(
    0xC50A7E93,
    0xF395,
    0x4834,
    [0x9E, 0xF6, 0x7F, 0xA9, 0x9D, 0xE5, 0x09, 0x66],
);
pub const IID_IDIRECTSOUNDBUFFER: GUID = GUID::new(0x279AFA85, 0x4981, 0x11CE, DS_TAIL);
pub const IID_IDIRECTSOUNDBUFFER8: GUID = GUID::new(
    0x6825A449,
    0x7524,
    0x4D82,
    [0x92, 0x0F, 0x50, 0xE3, 0x6A, 0xB3, 0xAB, 0x1E],
);
pub const IID_IDIRECTSOUNDNOTIFY: GUID = GUID::new(
    0xB0210783,
    0x89cd,
    0x11d0,
    [0xAF, 0x08, 0x00, 0xA0, 0xC9, 0x25, 0xCD, 0x16],
);
pub const IID_IDIRECTSOUND3DLISTENER: GUID = GUID::new(0x279AFA84, 0x4981, 0x11CE, DS_TAIL);
pub const IID_IDIRECTSOUND3DBUFFER: GUID = GUID::new(0x279AFA86, 0x4981, 0x11CE, DS_TAIL);
pub const IID_IKSPROPERTYSET: GUID = GUID::new(
    0x31efac30,
    0x515c,
    0x11d0,
    [0xa9, 0xaa, 0x00, 0xaa, 0x00, 0x61, 0xbe, 0x93],
);
const DEF_TAIL: [u8; 8] = [0xAA, 0xF1, 0x4D, 0xDA, 0x8F, 0x2B, 0x5C, 0x03];
pub const DSDEVID_DEFAULTPLAYBACK: GUID = GUID::new(0xDEF00000, 0x9C6D, 0x47ED, DEF_TAIL);
pub const DSDEVID_DEFAULTCAPTURE: GUID = GUID::new(0xDEF00001, 0x9C6D, 0x47ED, DEF_TAIL);
pub const DSDEVID_DEFAULTVOICEPLAYBACK: GUID = GUID::new(0xDEF00002, 0x9C6D, 0x47ED, DEF_TAIL);
pub const DSDEVID_DEFAULTVOICECAPTURE: GUID = GUID::new(0xDEF00003, 0x9C6D, 0x47ED, DEF_TAIL);
pub const GUID_ALL_OBJECTS: GUID = GUID::new(
    0xaa114de5,
    0xc262,
    0x4169,
    [0xa1, 0xc8, 0x23, 0xd6, 0x98, 0xcc, 0x73, 0xb5],
);
pub const CLSID_MMDEVICEENUMERATOR: GUID = GUID::new(
    0xbcde0395,
    0xe52f,
    0x467c,
    [0x8e, 0x3d, 0xc4, 0x57, 0x92, 0x91, 0x69, 0x2e],
);
pub const IID_IMMDEVICEENUMERATOR: GUID = GUID::new(
    0xa95664d2,
    0x9614,
    0x4f35,
    [0xa7, 0x46, 0xde, 0x8d, 0xb6, 0x36, 0x17, 0xe6],
);
pub const IID_IAUDIOCLIENT: GUID = GUID::new(
    0x1cb9ad4c,
    0xdbfa,
    0x4c32,
    [0xb1, 0x78, 0xc2, 0xf5, 0x68, 0xa7, 0x03, 0xb2],
);
pub const IID_IAUDIOCLIENT3: GUID = GUID::new(
    0x7ed4ee07,
    0x8e67,
    0x4cd4,
    [0x8c, 0x1a, 0x2b, 0x7a, 0x59, 0x87, 0xad, 0x42],
);
pub const IID_IAUDIORENDERCLIENT: GUID = GUID::new(
    0xf294acfc,
    0x3146,
    0x4483,
    [0xa7, 0xbf, 0xad, 0xdc, 0xa7, 0xc2, 0x60, 0xe2],
);
pub const IID_IAUDIOSTREAMVOLUME: GUID = GUID::new(
    0x93014887,
    0x242d,
    0x4068,
    [0x8a, 0x15, 0xcf, 0x5e, 0x93, 0xb9, 0x0f, 0xe3],
);
pub const IID_IMEDIAOBJECT: GUID = GUID::new(
    0xd8ad0f58,
    0x5494,
    0x4102,
    [0x97, 0xc5, 0xec, 0x79, 0x8e, 0x59, 0xbc, 0xf4],
);
pub const IID_IMEDIAOBJECTINPLACE: GUID = GUID::new(
    0x651b9ad0,
    0x0fc7,
    0x4aa9,
    [0x95, 0x38, 0xd8, 0x99, 0x31, 0x01, 0x07, 0x41],
);
pub const KSDATAFORMAT_TYPE_AUDIO: GUID =
    GUID::new(0x73647561, 0, 0x10, [0x80, 0, 0, 0xaa, 0, 0x38, 0x9b, 0x71]);
pub const KSDATAFORMAT_SUBTYPE_IEEE_FLOAT: GUID =
    GUID::new(3, 0, 0x10, [0x80, 0, 0, 0xaa, 0, 0x38, 0x9b, 0x71]);
pub const KSDATAFORMAT_SUBTYPE_PCM: GUID =
    GUID::new(1, 0, 0x10, [0x80, 0, 0, 0xaa, 0, 0x38, 0x9b, 0x71]);
pub const FORMAT_WAVEFORMATEX: GUID = GUID::new(
    0x05589f81,
    0xc356,
    0x11ce,
    [0xbf, 0x01, 0x00, 0xaa, 0x00, 0x55, 0x59, 0x5a],
);

#[repr(C)]
pub struct PROPERTYKEY {
    pub fmtid: GUID,
    pub pid: u32,
}
const EP_FMTID: GUID = GUID::new(
    0x1da5d803,
    0xd492,
    0x4edd,
    [0x8c, 0x23, 0xe0, 0xc0, 0xff, 0xee, 0x7f, 0x0e],
);
pub const PKEY_AUDIOENDPOINT_PHYSICALSPEAKERS: PROPERTYKEY = PROPERTYKEY {
    fmtid: EP_FMTID,
    pid: 3,
};
pub const PKEY_AUDIOENDPOINT_GUID: PROPERTYKEY = PROPERTYKEY {
    fmtid: EP_FMTID,
    pid: 4,
};

/// PROPVARIANT (16 bytes on 32-bit, 24 on 64-bit): the type, then the value at offset 8.
#[repr(C)]
pub struct PROPVARIANT {
    pub vt: u16,
    pub r: [u16; 3],
    pub val: [usize; 2],
}
pub const VT_UI4: u16 = 19;
pub const VT_LPWSTR: u16 = 31;

pub const CLSCTX_INPROC_SERVER: u32 = 1;
pub const STGM_READ: u32 = 0;
pub const E_RENDER: u32 = 0;
pub const E_MULTIMEDIA: u32 = 1;
pub const E_COMMUNICATIONS: u32 = 2;
pub const DEVICE_STATE_ACTIVE: u32 = 1;
pub const AUDCLNT_SHAREMODE_SHARED: u32 = 0;
pub const AUDCLNT_STREAMFLAGS_EVENTCALLBACK: u32 = 0x0004_0000;
pub const AUDCLNT_STREAMFLAGS_NOPERSIST: u32 = 0x0008_0000;
pub const AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM: u32 = 0x8000_0000;
pub const THREAD_PRIORITY_TIME_CRITICAL: i32 = 15;

#[link(name = "kernel32")]
unsafe extern "system" {
    pub fn CreateEventW(sa: *mut c_void, manual: BOOL, initial: BOOL, name: *const u16) -> HANDLE;
    pub fn SetEvent(h: HANDLE) -> BOOL;
    pub fn CloseHandle(h: HANDLE) -> BOOL;
    pub fn WaitForSingleObject(h: HANDLE, ms: u32) -> u32;
    pub fn GetCurrentThread() -> HANDLE;
    pub fn SetThreadPriority(h: HANDLE, prio: i32) -> BOOL;
    pub fn GetEnvironmentVariableW(name: *const u16, buf: *mut u16, size: u32) -> u32;
}

// The i386 face takes its ole32 imports from rustc's own import entries (the same ole32.dll names,
// one descriptor): Ubuntu's i686 libole32.a lacks CoIncrementMTAUsage and CoDecrementMTAUsage, so
// the crate's i686 test harnesses did not link there.
#[cfg_attr(
    target_arch = "x86",
    link(name = "ole32", kind = "raw-dylib", import_name_type = "undecorated")
)]
#[cfg_attr(not(target_arch = "x86"), link(name = "ole32"))]
unsafe extern "system" {
    pub fn CoInitialize(r: *mut c_void) -> HRESULT;
    pub fn CoUninitialize();
    pub fn CoCreateInstance(
        clsid: *const GUID,
        outer: *mut c_void,
        ctx: u32,
        iid: *const GUID,
        out: *mut *mut c_void,
    ) -> HRESULT;
    pub fn CoTaskMemFree(p: *mut c_void);
    pub fn PropVariantClear(p: *mut PROPVARIANT) -> HRESULT;
    pub fn CLSIDFromString(s: *const u16, out: *mut GUID) -> HRESULT;
    pub fn CoIncrementMTAUsage(cookie: *mut *mut c_void) -> HRESULT;
    pub fn CoDecrementMTAUsage(cookie: *mut c_void) -> HRESULT;
}

/// An interface pointer's vtable slot `i`, as `F`.
///
/// # Safety
/// `p` is a live COM pointer whose vtable has a slot `i` of type `F` (a function pointer).
#[inline]
pub unsafe fn slot<F: Copy>(p: *mut c_void, i: usize) -> F {
    // SAFETY: the caller's contract: the first word of p is its vtable, slot i is an F.
    unsafe {
        let vt = *(p as *const *const usize);
        std::mem::transmute_copy::<usize, F>(&*vt.add(i))
    }
}

/// An owned interface pointer: Release on drop.
pub struct Com(pub *mut c_void);

// SAFETY: the mmdevapi and DMO objects dsound holds are free-threaded (Wine's and Windows'
// dsound call them from the app's threads and the mixer thread alike).
unsafe impl Send for Com {}
// SAFETY: as above.
unsafe impl Sync for Com {}

type Fn0 = unsafe extern "system" fn(*mut c_void) -> u32;
type FnQi = unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT;

impl Com {
    #[must_use]
    pub fn raw(&self) -> *mut c_void {
        self.0
    }

    /// QueryInterface.
    pub fn qi(&self, iid: &GUID) -> Result<Com, HRESULT> {
        let mut out = std::ptr::null_mut();
        // SAFETY: self is live; slot 0 is QueryInterface.
        let hr = unsafe { slot::<FnQi>(self.0, 0)(self.0, iid, &mut out) };
        if hr < 0 || out.is_null() {
            Err(if hr < 0 { hr } else { -1 })
        } else {
            Ok(Com(out))
        }
    }

    /// A call of vtable slot `i` with arguments `args` (each pointer-sized or smaller).
    ///
    /// # Safety
    /// Slot `i` takes exactly these arguments after `this`.
    pub unsafe fn call<F: Copy>(&self, i: usize) -> F {
        // SAFETY: the caller's contract.
        unsafe { slot::<F>(self.0, i) }
    }
}

impl Drop for Com {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: the reference this holds, given back once (slot 2 is Release).
            unsafe { slot::<Fn0>(self.0, 2)(self.0) };
        }
    }
}

/// Wide NUL-terminated string.
#[must_use]
pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

/// An environment variable's value (the Windows environment).
#[must_use]
pub fn env(name: &str) -> Option<String> {
    let n = wide(name);
    let mut buf = [0u16; 64];
    // SAFETY: n is NUL-terminated, buf is writable for its length.
    let len = unsafe { GetEnvironmentVariableW(n.as_ptr(), buf.as_mut_ptr(), buf.len() as u32) };
    if len == 0 || len as usize >= buf.len() {
        return None;
    }
    Some(String::from_utf16_lossy(&buf[..len as usize]))
}

/// An event (auto-reset, unsignalled).
pub struct Event(pub HANDLE);

// SAFETY: an event handle is usable from any thread.
unsafe impl Send for Event {}
// SAFETY: as above.
unsafe impl Sync for Event {}

impl Event {
    #[must_use]
    pub fn new() -> Option<Event> {
        // SAFETY: no attributes, no name.
        let h = unsafe { CreateEventW(std::ptr::null_mut(), 0, 0, std::ptr::null()) };
        (!h.is_null()).then_some(Event(h))
    }
    pub fn set(&self) {
        // SAFETY: a live event handle.
        unsafe { SetEvent(self.0) };
    }
    pub fn wait(&self, ms: u32) -> u32 {
        // SAFETY: a live event handle.
        unsafe { WaitForSingleObject(self.0, ms) }
    }
}

impl Drop for Event {
    fn drop(&mut self) {
        // SAFETY: the handle this owns, closed once.
        unsafe { CloseHandle(self.0) };
    }
}

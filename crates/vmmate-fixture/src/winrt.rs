//! `--winrt-appdata`: what an unpackaged app gets from `Windows.Storage.ApplicationData.Current`.
//!
//! Windows answers APPMODEL_ERROR_NO_PACKAGE (0x80073D54; .NET's InvalidOperationException,
//! which Microsoft.Data.Sqlite and other .NET 8/9 code catch). Wine's stub returned an
//! object whose LocalFolder fails with E_NOTIMPL, and ShareX 21 died on it (engine patch
//! 0030). Prints `activation=0x.. current=0x..` and exits 0 when
//! `current` is 0x80073D54.

use std::ffi::c_void;
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::core::{s, w};

type Hr = i32;
type CreateString = unsafe extern "system" fn(*const u16, u32, *mut *mut c_void) -> Hr;
type GetFactory = unsafe extern "system" fn(*mut c_void, *const [u8; 16], *mut *mut c_void) -> Hr;
type GetCurrent = unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> Hr;
type Release = unsafe extern "system" fn(*mut c_void) -> u32;
type RoInit = unsafe extern "system" fn(i32) -> Hr;

/// IApplicationDataStatics {5612147B-E843-45E3-94D8-06169E3C8E17}, little-endian GUID bytes.
const IID_STATICS: [u8; 16] = [
    0x7b, 0x14, 0x12, 0x56, 0x43, 0xe8, 0xe3, 0x45, 0x94, 0xd8, 0x06, 0x16, 0x9e, 0x3c, 0x8e, 0x17,
];
const NO_PACKAGE: Hr = 0x8007_3D54_u32 as Hr;

pub fn run() -> i32 {
    // SAFETY: plain Win32/WinRT calls; every pointer is checked before use and the vtable
    // slots are IApplicationDataStatics' documented layout (IInspectable + get_Current).
    unsafe {
        let Ok(combase) = LoadLibraryW(w!("combase.dll")) else {
            println!("no combase");
            return 2;
        };
        let (Some(ri), Some(cs), Some(gf)) = (
            GetProcAddress(combase, s!("RoInitialize")),
            GetProcAddress(combase, s!("WindowsCreateString")),
            GetProcAddress(combase, s!("RoGetActivationFactory")),
        ) else {
            println!("no WinRT exports");
            return 2;
        };
        let ri: RoInit = std::mem::transmute(ri);
        ri(1); // RO_INIT_MULTITHREADED, as .NET's WinRT interop does
        let cs: CreateString = std::mem::transmute(cs);
        let gf: GetFactory = std::mem::transmute(gf);
        let name: Vec<u16> = "Windows.Storage.ApplicationData".encode_utf16().collect();
        let mut hs = std::ptr::null_mut();
        if cs(name.as_ptr(), name.len() as u32, &mut hs) < 0 {
            return 2;
        }
        let mut statics = std::ptr::null_mut();
        let hr = gf(hs, &IID_STATICS, &mut statics);
        if hr < 0 || statics.is_null() {
            println!("activation=0x{:08x} current=none", hr as u32);
            return 1;
        }
        let vtbl = *(statics as *const *const usize);
        let get_current: GetCurrent = std::mem::transmute(*vtbl.add(6));
        let release: Release = std::mem::transmute(*vtbl.add(2));
        let mut data = std::ptr::null_mut();
        let cur = get_current(statics, &mut data);
        if !data.is_null() {
            let dv = *(data as *const *const usize);
            let rel: Release = std::mem::transmute(*dv.add(2));
            rel(data);
        }
        release(statics);
        println!(
            "activation=0x{:08x} current=0x{:08x}",
            hr as u32, cur as u32
        );
        if cur == NO_PACKAGE { 0 } else { 1 }
    }
}

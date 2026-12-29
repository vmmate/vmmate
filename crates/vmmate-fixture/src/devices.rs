//! Device grants (docs/designs/mac-file-grants.md 1.5): the clipboard and game controllers as a
//! Windows app sees them.
//!
//! - `--clip-set <text>`: puts `text` on the Windows clipboard (CF_UNICODETEXT); prints `set ok`.
//! - `--clip-get`: prints `clip: <text>` (the clipboard's CF_UNICODETEXT) or `clip: <none>`.
//! - `--pads`: the game controllers DirectInput 8 (attached game controllers), winmm (joystick
//!   ids with capabilities) and XInput (connected user indices) list: `dinput N`, `winmm N`,
//!   `xinput N`, each `error` when the API itself failed. Nothing is read from a device.
//!
//! Every API is loaded at run time (user32, kernel32, dinput8, winmm, xinput1_4), so the
//! fixture links nothing new.

use std::ffi::c_void;
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::core::{PCSTR, PCWSTR};

const CF_UNICODETEXT: u32 = 13;
const GMEM_MOVEABLE: u32 = 2;

fn proc(dll: &str, name: &str) -> Option<unsafe extern "system" fn() -> isize> {
    let wide: Vec<u16> = dll.encode_utf16().chain(Some(0)).collect();
    let cname: Vec<u8> = name.bytes().chain(Some(0)).collect();
    // SAFETY: NUL-terminated names; a missing DLL or export is None.
    unsafe {
        let h = LoadLibraryW(PCWSTR(wide.as_ptr())).ok()?;
        GetProcAddress(h, PCSTR(cname.as_ptr()))
    }
}

macro_rules! api {
    ($dll:expr, $name:expr, $ty:ty) => {
        match proc($dll, $name) {
            // SAFETY: the export's documented signature.
            Some(f) => unsafe {
                std::mem::transmute::<unsafe extern "system" fn() -> isize, $ty>(f)
            },
            None => {
                println!("no {}", $name);
                return 2;
            }
        }
    };
}

type OpenClipboard = unsafe extern "system" fn(*mut c_void) -> i32;
type NoArgs = unsafe extern "system" fn() -> i32;
type SetClipboardData = unsafe extern "system" fn(u32, *mut c_void) -> *mut c_void;
type GetClipboardData = unsafe extern "system" fn(u32) -> *mut c_void;
type GlobalAlloc = unsafe extern "system" fn(u32, usize) -> *mut c_void;
type GlobalLock = unsafe extern "system" fn(*mut c_void) -> *mut c_void;
type GlobalUnlock = unsafe extern "system" fn(*mut c_void) -> i32;
type GlobalSize = unsafe extern "system" fn(*mut c_void) -> usize;

/// OpenClipboard, retried: another process may hold it for a moment (the clipboard manager).
fn open(open: OpenClipboard) -> bool {
    for _ in 0..50 {
        // SAFETY: no owner window.
        if unsafe { open(std::ptr::null_mut()) } != 0 {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    false
}

pub fn clip_set(text: &str) -> i32 {
    let open_cb = api!("user32.dll", "OpenClipboard", OpenClipboard);
    let empty = api!("user32.dll", "EmptyClipboard", NoArgs);
    let close = api!("user32.dll", "CloseClipboard", NoArgs);
    let set = api!("user32.dll", "SetClipboardData", SetClipboardData);
    let alloc = api!("kernel32.dll", "GlobalAlloc", GlobalAlloc);
    let lock = api!("kernel32.dll", "GlobalLock", GlobalLock);
    let unlock = api!("kernel32.dll", "GlobalUnlock", GlobalUnlock);
    let wide: Vec<u16> = text.encode_utf16().chain(Some(0)).collect();
    if !open(open_cb) {
        println!("open failed");
        return 1;
    }
    // SAFETY: the clipboard is open; the memory block holds `wide` exactly and is handed to
    // the clipboard (which owns it after SetClipboardData).
    let ok = unsafe {
        empty();
        let h = alloc(GMEM_MOVEABLE, wide.len() * 2);
        let p = if h.is_null() {
            std::ptr::null_mut()
        } else {
            lock(h)
        };
        if p.is_null() {
            false
        } else {
            std::ptr::copy_nonoverlapping(wide.as_ptr(), p.cast::<u16>(), wide.len());
            unlock(h);
            !set(CF_UNICODETEXT, h).is_null()
        }
    };
    // SAFETY: opened above.
    unsafe { close() };
    println!("{}", if ok { "set ok" } else { "set failed" });
    i32::from(!ok)
}

pub fn clip_get() -> i32 {
    let open_cb = api!("user32.dll", "OpenClipboard", OpenClipboard);
    let close = api!("user32.dll", "CloseClipboard", NoArgs);
    let get = api!("user32.dll", "GetClipboardData", GetClipboardData);
    let lock = api!("kernel32.dll", "GlobalLock", GlobalLock);
    let unlock = api!("kernel32.dll", "GlobalUnlock", GlobalUnlock);
    let size = api!("kernel32.dll", "GlobalSize", GlobalSize);
    if !open(open_cb) {
        println!("open failed");
        return 1;
    }
    // SAFETY: the clipboard is open; the block is read within its GlobalSize, up to its NUL.
    let text = unsafe {
        let h = get(CF_UNICODETEXT);
        let p = if h.is_null() {
            std::ptr::null_mut()
        } else {
            lock(h)
        };
        if p.is_null() {
            None
        } else {
            let n = size(h) / 2;
            let s = std::slice::from_raw_parts(p.cast::<u16>(), n);
            let end = s.iter().position(|&c| c == 0).unwrap_or(n);
            let t = String::from_utf16_lossy(&s[..end]);
            unlock(h);
            Some(t)
        }
    };
    // SAFETY: opened above.
    unsafe { close() };
    println!("clip: {}", text.as_deref().unwrap_or("<none>"));
    0
}

type DirectInput8Create = unsafe extern "system" fn(
    *mut c_void,
    u32,
    *const [u8; 16],
    *mut *mut c_void,
    *mut c_void,
) -> i32;
type EnumDevices = unsafe extern "system" fn(
    *mut c_void,
    u32,
    unsafe extern "system" fn(*const c_void, *mut c_void) -> i32,
    *mut c_void,
    u32,
) -> i32;
type Release = unsafe extern "system" fn(*mut c_void) -> u32;
type GetModuleHandleW = unsafe extern "system" fn(*const u16) -> *mut c_void;
type JoyGetNumDevs = unsafe extern "system" fn() -> u32;
type JoyGetDevCapsW = unsafe extern "system" fn(usize, *mut c_void, u32) -> u32;
type XInputGetState = unsafe extern "system" fn(u32, *mut c_void) -> u32;

/// IID_IDirectInput8W {BF798031-483A-4DA2-AA99-5D64ED369700}, little-endian GUID bytes.
const IID_DI8W: [u8; 16] = [
    0x31, 0x80, 0x79, 0xbf, 0x3a, 0x48, 0xa2, 0x4d, 0xaa, 0x99, 0x5d, 0x64, 0xed, 0x36, 0x97, 0x00,
];
const DI8DEVCLASS_GAMECTRL: u32 = 4;
const DIEDFL_ATTACHEDONLY: u32 = 1;

unsafe extern "system" fn count_device(_inst: *const c_void, n: *mut c_void) -> i32 {
    // SAFETY: `n` is the counter pads() passes.
    unsafe { *n.cast::<u32>() += 1 };
    1 // DIENUM_CONTINUE
}

pub fn pads() -> i32 {
    let create = api!("dinput8.dll", "DirectInput8Create", DirectInput8Create);
    let module = api!("kernel32.dll", "GetModuleHandleW", GetModuleHandleW);
    let num = api!("winmm.dll", "joyGetNumDevs", JoyGetNumDevs);
    let caps = api!("winmm.dll", "joyGetDevCapsW", JoyGetDevCapsW);
    let xstate = api!("xinput1_4.dll", "XInputGetState", XInputGetState);
    // SAFETY: IDirectInput8W's documented vtable (IUnknown, CreateDevice, EnumDevices); the
    // object is released once.
    let dinput = unsafe {
        let mut di = std::ptr::null_mut();
        let hr = create(
            module(std::ptr::null()),
            0x0800,
            &IID_DI8W,
            &mut di,
            std::ptr::null_mut(),
        );
        if hr < 0 || di.is_null() {
            None
        } else {
            let vtbl = *(di as *const *const usize);
            let enum_devices: EnumDevices = std::mem::transmute(*vtbl.add(4));
            let release: Release = std::mem::transmute(*vtbl.add(2));
            let mut n = 0u32;
            let hr = enum_devices(
                di,
                DI8DEVCLASS_GAMECTRL,
                count_device,
                (&mut n as *mut u32).cast(),
                DIEDFL_ATTACHEDONLY,
            );
            release(di);
            (hr >= 0).then_some(n)
        }
    };
    // winmm: ids that answer joyGetDevCapsW (JOYCAPSW is 728 bytes)
    let mut buf = [0u8; 728];
    // SAFETY: a buffer of JOYCAPSW's size.
    let winmm = unsafe {
        (0..num().min(16) as usize)
            .filter(|&i| caps(i, buf.as_mut_ptr().cast(), buf.len() as u32) == 0)
            .count()
    };
    // XInput: connected user indices (XINPUT_STATE is 16 bytes)
    let mut st = [0u8; 16];
    // SAFETY: a buffer of XINPUT_STATE's size.
    let xinput = unsafe {
        (0..4)
            .filter(|&i| xstate(i, st.as_mut_ptr().cast()) == 0)
            .count()
    };
    match dinput {
        Some(n) => println!("dinput {n}"),
        None => println!("dinput error"),
    }
    println!("winmm {winmm}");
    println!("xinput {xinput}");
    i32::from(dinput.is_none())
}

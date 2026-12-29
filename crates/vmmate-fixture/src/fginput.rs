//! `--fg-input`: a game-like window that acts on input only while it is the foreground window
//! (docs/compat/games-steam.md finding 2; e2e `fg-input`). Window "vmmate fginput" reads the
//! keyboard and mouse every way games do and appends one line per observation to
//! `C:\vmmate\fginput.log`, prefixed `accept` while it is the foreground window and `ignored`
//! otherwise:
//!
//! - window messages: `wm_keydown vk=0x41 ctrl=0 shift=0`, `wm_lbuttondown`, `wm_rbuttondown`;
//! - raw input registered for foreground delivery only (no RIDEV_INPUTSINK): `raw_key vk=..`,
//!   `raw_mouse down` / `raw_mouse rdown`; or, with `--fg-input dinput` (see `run`),
//! - DirectInput 8, keyboard and mouse, each with a DISCL_FOREGROUND and a DISCL_BACKGROUND
//!   (non-exclusive) device, polled with GetDeviceState every 10 ms: `di_kbd_fg dik=0x1e`,
//!   `di_kbd_bg ..`, `di_mouse_fg b0`, `di_mouse_bg b0`;
//! - GetAsyncKeyState, polled likewise: `async vk=0x41`.
//!
//! Focus changes are logged without a prefix: `activateapp 1`, `activate 1`, `setfocus`,
//! `killfocus`, `foreground 1`. It also starts a second process (`--fg-decoy`) whose window
//! "vmmate fginput decoy" takes the foreground (`decoy foreground=1`), so the test window
//! starts in the background, as a game behind a launcher does. The decoy exits with the window.

use std::ffi::c_void;
use std::io::Write as _;
use std::sync::atomic::{AtomicIsize, Ordering};
use windows::Win32::Foundation::*;
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::*;

const LOG: &str = "C:\\vmmate\\fginput.log";

fn log(line: &str) {
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(LOG)
    {
        let _ = writeln!(f, "{line}");
    }
}

#[repr(C)]
struct RawInputDevice {
    usage_page: u16,
    usage: u16,
    flags: u32,
    target: isize,
}

#[repr(C)]
struct RawInputHeader {
    kind: u32,
    size: u32,
    device: usize,
    wparam: usize,
}

#[link(name = "user32")]
unsafe extern "system" {
    fn GetAsyncKeyState(vk: i32) -> i16;
    fn GetKeyState(vk: i32) -> i16;
    fn RegisterRawInputDevices(devs: *const RawInputDevice, n: u32, size: u32) -> i32;
    fn GetRawInputData(h: isize, cmd: u32, data: *mut c_void, size: *mut u32, hdr: u32) -> u32;
}

const RID_INPUT: u32 = 0x1000_0003;
const RIM_TYPEMOUSE: u32 = 0;
const RIM_TYPEKEYBOARD: u32 = 1;
const RI_KEY_BREAK: u16 = 1;
const RI_MOUSE_LEFT_BUTTON_DOWN: u16 = 0x0001;
const RI_MOUSE_RIGHT_BUTTON_DOWN: u16 = 0x0004;

static MAIN: AtomicIsize = AtomicIsize::new(0);

fn foreground() -> bool {
    let main = MAIN.load(Ordering::Relaxed);
    // SAFETY: plain query.
    main != 0 && unsafe { GetForegroundWindow() }.0 as isize == main
}

/// One observed input, prefixed by whether the window accepts it (it is foreground).
fn seen(what: &str) {
    log(&format!(
        "{} {what}",
        if foreground() { "accept" } else { "ignored" }
    ));
}

// ---- DirectInput 8 through its vtables (dinput8.dll loaded at run time) ----

#[repr(C)]
struct Guid(u32, u16, u16, [u8; 8]);
const BFC7: [u8; 8] = [0xBF, 0xC7, 0x44, 0x45, 0x53, 0x54, 0x00, 0x00];
static IID_DI8W: Guid = Guid(
    0xBF79_8031,
    0x483A,
    0x4DA2,
    [0xAA, 0x99, 0x5D, 0x64, 0xED, 0x36, 0x97, 0x00],
);
static GUID_SYS_MOUSE: Guid = Guid(0x6F1D_2B60, 0xD5A0, 0x11CF, BFC7);
static GUID_SYS_KEYBOARD: Guid = Guid(0x6F1D_2B61, 0xD5A0, 0x11CF, BFC7);
static GUID_KEY: Guid = Guid(0x5572_8220, 0xD33C, 0x11CF, BFC7);
static GUID_X: Guid = Guid(0xA36D_02E0, 0xC9F3, 0x11CF, BFC7);
static GUID_Y: Guid = Guid(0xA36D_02E1, 0xC9F3, 0x11CF, BFC7);
static GUID_Z: Guid = Guid(0xA36D_02E2, 0xC9F3, 0x11CF, BFC7);
static GUID_BUTTON: Guid = Guid(0xA36D_02F0, 0xC9F3, 0x11CF, BFC7);

#[repr(C)]
struct ObjFormat {
    guid: *const Guid,
    ofs: u32,
    kind: u32,
    flags: u32,
}

#[repr(C)]
struct DataFormat {
    size: u32,
    obj_size: u32,
    flags: u32,
    data_size: u32,
    num_objs: u32,
    objs: *const ObjFormat,
}

const DIDF_RELAXIS: u32 = 2;
const DIDFT_AXIS: u32 = 3;
const DIDFT_BUTTON: u32 = 0x0C;
const DIDFT_ANYINSTANCE: u32 = 0x00FF_FF00;
const DIDFT_OPTIONAL: u32 = 0x8000_0000;
const DISCL_NONEXCLUSIVE: u32 = 2;
const DISCL_FOREGROUND: u32 = 4;
const DISCL_BACKGROUND: u32 = 8;

/// Wine's c_dfDIKeyboard: 256 optional key buttons, one byte each.
fn keyboard_format() -> &'static DataFormat {
    let objs: Vec<ObjFormat> = (0..256u32)
        .map(|i| ObjFormat {
            guid: &GUID_KEY,
            ofs: i,
            kind: DIDFT_OPTIONAL | DIDFT_BUTTON | (i << 8),
            flags: 0,
        })
        .collect();
    let objs = Box::leak(objs.into_boxed_slice());
    Box::leak(Box::new(DataFormat {
        size: std::mem::size_of::<DataFormat>() as u32,
        obj_size: std::mem::size_of::<ObjFormat>() as u32,
        flags: DIDF_RELAXIS,
        data_size: 256,
        num_objs: objs.len() as u32,
        objs: objs.as_ptr(),
    }))
}

/// Wine's c_dfDIMouse: DIMOUSESTATE (lX, lY, lZ, 4 buttons; 16 bytes).
fn mouse_format() -> &'static DataFormat {
    let any = DIDFT_ANYINSTANCE;
    let objs = vec![
        ObjFormat {
            guid: &GUID_X,
            ofs: 0,
            kind: any | DIDFT_AXIS,
            flags: 0,
        },
        ObjFormat {
            guid: &GUID_Y,
            ofs: 4,
            kind: any | DIDFT_AXIS,
            flags: 0,
        },
        ObjFormat {
            guid: &GUID_Z,
            ofs: 8,
            kind: DIDFT_OPTIONAL | any | DIDFT_AXIS,
            flags: 0,
        },
        ObjFormat {
            guid: &GUID_BUTTON,
            ofs: 12,
            kind: any | DIDFT_BUTTON,
            flags: 0,
        },
        ObjFormat {
            guid: &GUID_BUTTON,
            ofs: 13,
            kind: any | DIDFT_BUTTON,
            flags: 0,
        },
        ObjFormat {
            guid: &GUID_BUTTON,
            ofs: 14,
            kind: DIDFT_OPTIONAL | any | DIDFT_BUTTON,
            flags: 0,
        },
        ObjFormat {
            guid: &GUID_BUTTON,
            ofs: 15,
            kind: DIDFT_OPTIONAL | any | DIDFT_BUTTON,
            flags: 0,
        },
    ];
    let objs = Box::leak(objs.into_boxed_slice());
    Box::leak(Box::new(DataFormat {
        size: std::mem::size_of::<DataFormat>() as u32,
        obj_size: std::mem::size_of::<ObjFormat>() as u32,
        flags: DIDF_RELAXIS,
        data_size: 16,
        num_objs: objs.len() as u32,
        objs: objs.as_ptr(),
    }))
}

type Create8 =
    unsafe extern "system" fn(isize, u32, *const Guid, *mut *mut c_void, *mut c_void) -> i32;
type CreateDevice =
    unsafe extern "system" fn(*mut c_void, *const Guid, *mut *mut c_void, *mut c_void) -> i32;
type NoArgs = unsafe extern "system" fn(*mut c_void) -> i32;
type GetState = unsafe extern "system" fn(*mut c_void, u32, *mut u8) -> i32;
type SetFormat = unsafe extern "system" fn(*mut c_void, *const DataFormat) -> i32;
type SetCoop = unsafe extern "system" fn(*mut c_void, isize, u32) -> i32;

/// One DirectInput device the window polls.
struct Device {
    name: &'static str,
    dev: *mut c_void,
    foreground_only: bool,
    acquired: bool,
    keyboard: bool,
    last: [u8; 256],
}

impl Device {
    fn method<T>(&self, index: usize) -> T {
        // SAFETY: IDirectInputDevice8W's documented vtable; T is that slot's signature.
        unsafe {
            let vtbl = *(self.dev as *const *const usize);
            std::mem::transmute_copy::<usize, T>(&*vtbl.add(index))
        }
    }

    fn poll(&mut self) {
        if !self.acquired {
            if self.foreground_only && !foreground() {
                return;
            }
            let acquire: NoArgs = self.method(7);
            // SAFETY: our device.
            let hr = unsafe { acquire(self.dev) };
            if hr < 0 {
                return;
            }
            self.acquired = true;
            self.last = [0; 256];
        }
        let get: GetState = self.method(9);
        let mut st = [0u8; 256];
        let n = if self.keyboard { 256 } else { 16 };
        // SAFETY: a buffer of the data format's size.
        let hr = unsafe { get(self.dev, n, st.as_mut_ptr()) };
        if hr < 0 {
            // DIERR_INPUTLOST / DIERR_NOTACQUIRED: the window went to the background
            self.acquired = false;
            return;
        }
        if self.keyboard {
            for (dik, (now, before)) in st.iter().zip(self.last.iter()).enumerate() {
                if now & 0x80 != 0 && before & 0x80 == 0 {
                    seen(&format!("{} dik=0x{dik:02x}", self.name));
                }
            }
        } else {
            for b in 0..2 {
                if st[12 + b] & 0x80 != 0 && self.last[12 + b] & 0x80 == 0 {
                    seen(&format!("{} b{b}", self.name));
                }
            }
        }
        self.last = st;
    }
}

fn dinput_devices(hwnd: HWND) -> Vec<Device> {
    let mut out = Vec::new();
    // SAFETY: DirectInput8Create's documented signature, IDirectInput8W's vtable (CreateDevice
    // is slot 3) and IDirectInputDevice8W's (SetDataFormat 11, SetCooperativeLevel 13).
    unsafe {
        let Ok(dll) = LoadLibraryW(w!("dinput8.dll")) else {
            log("dinput8 missing");
            return out;
        };
        let Some(create) = GetProcAddress(dll, s!("DirectInput8Create")) else {
            log("DirectInput8Create missing");
            return out;
        };
        let create: Create8 = std::mem::transmute(create);
        let inst = GetModuleHandleW(None).map(|m| m.0 as isize).unwrap_or(0);
        let mut di = std::ptr::null_mut();
        if create(inst, 0x0800, &IID_DI8W, &mut di, std::ptr::null_mut()) < 0 || di.is_null() {
            log("DirectInput8Create failed");
            return out;
        }
        let vtbl = *(di as *const *const usize);
        let create_device: CreateDevice = std::mem::transmute(*vtbl.add(3));
        // Background devices first: Wine's DirectInput registers its raw input when the first
        // device of a kind is acquired and does not re-register when a later one adds
        // RIDEV_INPUTSINK (dinput_main.c update_devices compares only the target), so a
        // foreground device acquired first would leave the background one deaf in the background.
        for (name, guid, keyboard, coop) in [
            ("di_kbd_bg", &GUID_SYS_KEYBOARD, true, DISCL_BACKGROUND),
            ("di_kbd_fg", &GUID_SYS_KEYBOARD, true, DISCL_FOREGROUND),
            ("di_mouse_bg", &GUID_SYS_MOUSE, false, DISCL_BACKGROUND),
            ("di_mouse_fg", &GUID_SYS_MOUSE, false, DISCL_FOREGROUND),
        ] {
            let mut dev = std::ptr::null_mut();
            if create_device(di, guid, &mut dev, std::ptr::null_mut()) < 0 || dev.is_null() {
                log(&format!("{name} CreateDevice failed"));
                continue;
            }
            let d = Device {
                name,
                dev,
                foreground_only: coop == DISCL_FOREGROUND,
                acquired: false,
                keyboard,
                last: [0; 256],
            };
            let set_format: SetFormat = d.method(11);
            let set_coop: SetCoop = d.method(13);
            let fmt = if keyboard {
                keyboard_format()
            } else {
                mouse_format()
            };
            let hr1 = set_format(dev, fmt);
            let hr2 = set_coop(dev, hwnd.0 as isize, coop | DISCL_NONEXCLUSIVE);
            if hr1 < 0 || hr2 < 0 {
                log(&format!("{name} setup failed 0x{hr1:08x} 0x{hr2:08x}"));
                continue;
            }
            out.push(d);
        }
    }
    out
}

// ---- the window ----

/// Virtual keys whose async state is polled: mouse buttons, Shift, Ctrl, space, 0-9, A-Z.
fn polled_keys() -> impl Iterator<Item = i32> {
    [0x01, 0x02, 0x10, 0x11, 0x20]
        .into_iter()
        .chain(0x30..=0x39)
        .chain(0x41..=0x5A)
}

struct State {
    devices: Vec<Device>,
    async_down: [bool; 256],
    was_foreground: bool,
}

thread_local! {
    static STATE: std::cell::RefCell<Option<State>> = const { std::cell::RefCell::new(None) };
}

fn tick() {
    STATE.with(|st| {
        // a message sent to the window while a tick runs (DirectInput's Acquire) skips its tick
        if let Ok(mut st) = st.try_borrow_mut()
            && let Some(st) = st.as_mut()
        {
            tick_with(st);
        }
    });
}

fn tick_with(st: &mut State) {
    let fg = foreground();
    if fg != st.was_foreground {
        log(&format!("foreground {}", fg as u8));
        st.was_foreground = fg;
    }
    for d in &mut st.devices {
        d.poll();
    }
    for vk in polled_keys() {
        // SAFETY: plain query.
        let r = unsafe { GetAsyncKeyState(vk) } as u16;
        let down = r & 0x8000 != 0 || r & 1 != 0;
        if down && !st.async_down[vk as usize] {
            seen(&format!("async vk=0x{vk:02x}"));
        }
        st.async_down[vk as usize] = r & 0x8000 != 0;
    }
}

fn raw_input(l: LPARAM) {
    let mut buf = [0u64; 16];
    let mut size = std::mem::size_of_val(&buf) as u32;
    let hdr = std::mem::size_of::<RawInputHeader>();
    // SAFETY: an 8-byte aligned buffer of `size` bytes.
    let n = unsafe {
        GetRawInputData(
            l.0,
            RID_INPUT,
            buf.as_mut_ptr().cast(),
            &mut size,
            hdr as u32,
        )
    };
    if n == u32::MAX || (n as usize) < hdr + 12 {
        return;
    }
    let bytes: &[u8] = bytemuck(&buf);
    let kind = u32::from_le_bytes(bytes[0..4].try_into().unwrap_or_default());
    let body = &bytes[hdr..];
    let u16_at = |o: usize| u16::from_le_bytes([body[o], body[o + 1]]);
    match kind {
        RIM_TYPEKEYBOARD => {
            // RAWKEYBOARD: MakeCode, Flags, Reserved, VKey
            if u16_at(2) & RI_KEY_BREAK == 0 {
                seen(&format!("raw_key vk=0x{:02x}", u16_at(6)));
            }
        }
        RIM_TYPEMOUSE => {
            // RAWMOUSE: usFlags, (padding), usButtonFlags at 4
            let b = u16_at(4);
            if b & RI_MOUSE_LEFT_BUTTON_DOWN != 0 {
                seen("raw_mouse down");
            }
            if b & RI_MOUSE_RIGHT_BUTTON_DOWN != 0 {
                seen("raw_mouse rdown");
            }
        }
        _ => {}
    }
}

fn bytemuck(b: &[u64; 16]) -> &[u8] {
    // SAFETY: u64s viewed as their bytes.
    unsafe { std::slice::from_raw_parts(b.as_ptr().cast(), 128) }
}

extern "system" fn wndproc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    // SAFETY: plain query of this thread's key state.
    let held = |vk: i32| (unsafe { GetKeyState(vk) } as u16 & 0x8000 != 0) as u8;
    match m {
        WM_TIMER | WM_APP => tick(),
        WM_INPUT => raw_input(l),
        WM_ACTIVATEAPP => log(&format!("activateapp {}", (w.0 != 0) as u8)),
        WM_ACTIVATE => {
            let active = w.0 & 0xFFFF != 0;
            log(&format!("activate {}", active as u8));
            if active {
                // as games do: (re)acquire the foreground devices on activation (a posted
                // message comes out before the input that follows the activation)
                // SAFETY: our own window.
                unsafe {
                    let _ = PostMessageW(Some(h), WM_APP, WPARAM(0), LPARAM(0));
                }
            }
        }
        WM_SETFOCUS => log("setfocus"),
        WM_KILLFOCUS => log("killfocus"),
        WM_KEYDOWN | WM_SYSKEYDOWN => seen(&format!(
            "wm_keydown vk=0x{:02x} ctrl={} shift={}",
            w.0,
            held(0x11),
            held(0x10)
        )),
        WM_LBUTTONDOWN => seen("wm_lbuttondown"),
        WM_RBUTTONDOWN => seen("wm_rbuttondown"),
        WM_DESTROY => {
            // SAFETY: plain call.
            unsafe { PostQuitMessage(0) };
            return LRESULT(0);
        }
        _ => {}
    }
    // SAFETY: default processing (activation, focus) as any window.
    unsafe { DefWindowProcW(h, m, w, l) }
}

fn window(class: PCWSTR, title: PCWSTR, proc_: WNDPROC, x: i32, w: i32, h: i32) -> Option<HWND> {
    // SAFETY: Win32 calls with valid arguments.
    unsafe {
        let inst = GetModuleHandleW(None).ok()?;
        let wc = WNDCLASSW {
            lpfnWndProc: proc_,
            hInstance: inst.into(),
            lpszClassName: class,
            ..Default::default()
        };
        RegisterClassW(&wc);
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class,
            title,
            WS_OVERLAPPEDWINDOW | WS_VISIBLE,
            x,
            40,
            w,
            h,
            None,
            None,
            Some(inst.into()),
            None,
        )
        .ok()
    }
}

fn pump() {
    let mut msg = MSG::default();
    // SAFETY: message loop on this thread's queue.
    unsafe {
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

/// `dinput`: read through DirectInput 8 instead of the window's own raw input. Wine's DirectInput 8
/// reads the keyboard and mouse through raw input registered to its own window, and a process has
/// one raw input registration per device type, so one run cannot test both.
pub fn run(dinput: bool) -> i32 {
    let _ = std::fs::remove_file(LOG);
    let Some(hwnd) = window(
        w!("VmmateFgInput"),
        w!("vmmate fginput"),
        Some(wndproc),
        40,
        400,
        300,
    ) else {
        return 3;
    };
    MAIN.store(hwnd.0 as isize, Ordering::Relaxed);
    let devs = [
        RawInputDevice {
            usage_page: 1,
            usage: 6,
            flags: 0,
            target: hwnd.0 as isize,
        },
        RawInputDevice {
            usage_page: 1,
            usage: 2,
            flags: 0,
            target: hwnd.0 as isize,
        },
    ];
    let (raw, devices) = if dinput {
        (0, dinput_devices(hwnd))
    } else {
        // SAFETY: two valid RAWINPUTDEVICE entries.
        let raw = unsafe {
            RegisterRawInputDevices(
                devs.as_ptr(),
                2,
                std::mem::size_of::<RawInputDevice>() as u32,
            )
        };
        (raw, Vec::new())
    };
    log(&format!(
        "ready hwnd={} raw={} dinput={}",
        hwnd.0 as isize,
        raw,
        devices.len()
    ));
    STATE.set(Some(State {
        devices,
        async_down: [false; 256],
        was_foreground: false,
    }));
    // SAFETY: our own window.
    unsafe { SetTimer(Some(hwnd), 1, 10, None) };
    if let Ok(me) = std::env::current_exe() {
        let _ = std::process::Command::new(me).arg("--fg-decoy").spawn();
    }
    pump();
    0
}

extern "system" fn decoy_proc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match m {
        WM_TIMER => {
            // SAFETY: plain queries.
            unsafe {
                if FindWindowW(w!("VmmateFgInput"), PCWSTR::null()).is_err() {
                    let _ = DestroyWindow(h);
                }
            }
        }
        WM_ACTIVATEAPP => log(&format!("decoy activateapp {}", (w.0 != 0) as u8)),
        WM_DESTROY => {
            // SAFETY: plain call.
            unsafe { PostQuitMessage(0) };
            return LRESULT(0);
        }
        _ => {}
    }
    // SAFETY: default processing.
    unsafe { DefWindowProcW(h, m, w, l) }
}

/// `--fg-decoy`: the window that holds the foreground until the test moves it.
pub fn decoy() -> i32 {
    let Some(hwnd) = window(
        w!("VmmateFgDecoy"),
        w!("vmmate fginput decoy"),
        Some(decoy_proc),
        500,
        300,
        200,
    ) else {
        return 3;
    };
    // SAFETY: our own window; the first SetForegroundWindow of a process is allowed.
    unsafe {
        let _ = SetForegroundWindow(hwnd);
        SetTimer(Some(hwnd), 1, 200, None);
    }
    for _ in 0..100 {
        // SAFETY: plain query.
        if unsafe { GetForegroundWindow() } == hwnd {
            log("decoy foreground=1");
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    pump();
    0
}

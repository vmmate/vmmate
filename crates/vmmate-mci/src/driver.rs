//! The MCI driver entry point: DriverProc, as an installable MCI driver exports it (registered
//! as `cdaudio=vmmate_mcicda.dll` under HKLM\Software\Microsoft\Windows NT\CurrentVersion\MCI,
//! where Wine's winmm looks first, and in system.ini [mci]; Windows itself reads MCI32).
//! winmm sends every message of a device from the thread that opened it (other threads get
//! MCIERR_INVALID_DEVICE_NAME), so a play with MCI_WAIT blocking under the device lock blocks
//! nothing else, and no message is in flight when the device closes.
//! Written from the MCI driver documentation: DRV_OPEN receives MCI_OPEN_DRIVER_PARMS and
//! answers the device type and "no custom command table" (winmm parses command strings with
//! its own CD audio table), then the MCI_* messages arrive with their flags and PARMS block.
//!
//! When no disc is found for the process, the instance forwards every message to Wine's own
//! mcicda.dll, so a machine without a virtual disc behaves exactly as before.
//!
//! mmsystem.h and mmddk.h declare these structures byte-packed (`#pragma pack(1)`), so on
//! x86-64 a pointer may follow a 4-byte field unaligned (MCI_OPEN_PARMS, MCI_OPEN_DRIVER_PARMS):
//! every block here is `repr(C, packed)` and read by value.
//!
//! Every PARMS block comes from the application (through winmm): it is read only where its
//! documented layout says, strings are read up to a bound, and a null block is refused unless
//! the message needs nothing from it.

use crate::device::{Device, Hwnd, mci};
use crate::discover;
use crate::out::{self, WaveOut};
use std::ffi::c_void;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

const DRV_LOAD: u32 = 1;
const DRV_ENABLE: u32 = 2;
const DRV_OPEN: u32 = 3;
const DRV_CLOSE: u32 = 4;
const DRV_DISABLE: u32 = 5;
const DRV_FREE: u32 = 6;
const DRV_CONFIGURE: u32 = 7;
const DRV_QUERYCONFIGURE: u32 = 8;
const DRV_MCI_FIRST: u32 = 0x0800;

const MCI_OPEN_DRIVER: u32 = 0x0801;
const MCI_CLOSE_DRIVER: u32 = 0x0802;
const MCI_PLAY: u32 = 0x0806;
const MCI_SEEK: u32 = 0x0807;
const MCI_STOP: u32 = 0x0808;
const MCI_PAUSE: u32 = 0x0809;
const MCI_INFO: u32 = 0x080A;
const MCI_GETDEVCAPS: u32 = 0x080B;
const MCI_SET: u32 = 0x080D;
const MCI_RECORD: u32 = 0x080F;
const MCI_SAVE: u32 = 0x0813;
const MCI_STATUS: u32 = 0x0814;
const MCI_LOAD: u32 = 0x0850;
const MCI_RESUME: u32 = 0x0855;

const MCI_NO_COMMAND_TABLE: u32 = 0xFFFF;
/// The id of an open without MCI_OPEN_DRIVER_PARMS (instance ids count up from 1).
const SESSION: usize = usize::MAX;
const MCIERR_INVALID_DEVICE_ID: u32 = mci::ERR_BASE + 1;

#[repr(C, packed)]
struct OpenDriverParms {
    device_id: u32,
    params: *const u16,
    custom_table: u32,
    kind: u32,
}

#[repr(C, packed)]
struct OpenParms {
    callback: usize,
    device_id: u32,
    device_type: *const u16,
    element: *const u16,
    alias: *const u16,
}

#[repr(C, packed)]
struct PlayParms {
    callback: usize,
    from: u32,
    to: u32,
}

#[repr(C, packed)]
struct SeekParms {
    callback: usize,
    to: u32,
}

#[repr(C, packed)]
struct StatusParms {
    callback: usize,
    ret: usize,
    item: u32,
    track: u32,
}

#[repr(C, packed)]
struct InfoParms {
    callback: usize,
    ret: *mut u16,
    size: u32,
}

#[repr(C, packed)]
struct CapsParms {
    callback: usize,
    ret: u32,
    item: u32,
}

#[repr(C, packed)]
struct SetParms {
    callback: usize,
    time_format: u32,
    audio: u32,
}

// the packed layouts winmm builds (x86-64: a pointer after a 4-byte field is unaligned)
#[cfg(target_pointer_width = "64")]
const _: () = {
    assert!(std::mem::size_of::<OpenDriverParms>() == 20);
    assert!(std::mem::size_of::<OpenParms>() == 36);
    assert!(std::mem::size_of::<StatusParms>() == 24);
    assert!(std::mem::size_of::<InfoParms>() == 20);
};
#[cfg(target_pointer_width = "32")]
const _: () = {
    assert!(std::mem::size_of::<OpenDriverParms>() == 16);
    assert!(std::mem::size_of::<OpenParms>() == 20);
    assert!(std::mem::size_of::<StatusParms>() == 16);
    assert!(std::mem::size_of::<InfoParms>() == 12);
};

type DriverProcFn = unsafe extern "system" fn(usize, isize, u32, isize, isize) -> isize;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetModuleFileNameW(m: *mut c_void, buf: *mut u16, n: u32) -> u32;
    fn LoadLibraryW(name: *const u16) -> *mut c_void;
    fn GetProcAddress(m: *mut c_void, name: *const u8) -> *mut c_void;
}

enum Instance {
    Ours {
        dev: u32,
        device: Mutex<Device<WaveOut>>,
    },
    /// Wine's mcicda.dll instance.
    Wine(usize),
}

static INSTANCES: Mutex<Vec<(usize, Arc<Instance>)>> = Mutex::new(Vec::new());
static NEXT: Mutex<usize> = Mutex::new(1);

fn find(id: usize) -> Option<Arc<Instance>> {
    INSTANCES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .find(|(i, _)| *i == id)
        .map(|(_, x)| x.clone())
}

/// Wine's mcicda.dll DriverProc, loaded (and sent DRV_LOAD, DRV_ENABLE) on first use.
fn wine() -> Option<DriverProcFn> {
    static P: OnceLock<usize> = OnceLock::new();
    let p = *P.get_or_init(|| {
        let name: Vec<u16> = "mcicda.dll\0".encode_utf16().collect();
        // SAFETY: plain library load and symbol lookup with NUL-terminated names
        unsafe {
            let m = LoadLibraryW(name.as_ptr());
            if m.is_null() {
                return 0;
            }
            let f = GetProcAddress(m, c"DriverProc".as_ptr().cast());
            if f.is_null() {
                return 0;
            }
            let f: DriverProcFn = std::mem::transmute(f);
            f(0, 0, DRV_LOAD, 0, 0);
            f(0, 0, DRV_ENABLE, 0, 0);
            f as usize
        }
    });
    // SAFETY: a DriverProc address stored above
    (p != 0).then(|| unsafe { std::mem::transmute::<usize, DriverProcFn>(p) })
}

fn exe_path() -> Option<PathBuf> {
    let mut buf = vec![0u16; 1024];
    // SAFETY: buffer and its length
    let n = unsafe { GetModuleFileNameW(std::ptr::null_mut(), buf.as_mut_ptr(), buf.len() as u32) }
        as usize;
    (n > 0 && n < buf.len()).then(|| PathBuf::from(String::from_utf16_lossy(&buf[..n])))
}

/// The disc for this process (looked up at every open: a game may unpack its music late).
fn disc() -> Option<discover::Found> {
    let config = std::env::var("VMMATE_CDAUDIO").ok();
    let roots = discover::roots(
        config.as_deref(),
        exe_path().as_deref(),
        std::env::current_dir().ok().as_deref(),
    )?;
    discover::find(&roots)
}

/// A NUL-terminated wide string, at most `max` units.
///
/// # Safety
/// `p` is null or points at a NUL-terminated (or at least `max` units long) wide string.
unsafe fn wide<'a>(p: *const u16, max: usize) -> Option<&'a [u16]> {
    if p.is_null() {
        return None;
    }
    let mut n = 0;
    // SAFETY: per the contract
    while n < max && unsafe { *p.add(n) } != 0 {
        n += 1;
    }
    // SAFETY: n units were just read
    Some(unsafe { std::slice::from_raw_parts(p, n) })
}

fn open(hdrvr: isize, lp1: isize, lp2: isize) -> isize {
    let parms = lp2 as *mut OpenDriverParms;
    if parms.is_null() {
        // the session (or configuration) open of the two-phase scheme: no device
        return SESSION as isize;
    }
    let inst = match disc() {
        Some(found) => {
            // SAFETY: winmm's MCI_OPEN_DRIVER_PARMS for this open
            let dev = unsafe { (*parms).device_id };
            let disc = Arc::new(found.disc);
            let player = WaveOut::new(disc.clone(), dev);
            // SAFETY: as above
            unsafe {
                (*parms).custom_table = MCI_NO_COMMAND_TABLE;
                (*parms).kind = mci::DEVTYPE_CD_AUDIO;
            }
            Instance::Ours {
                dev,
                device: Mutex::new(Device::new((*disc).clone(), player)),
            }
        }
        None => {
            let Some(f) = wine() else { return 0 };
            // SAFETY: Wine's DriverProc with the parameters winmm gave us
            let inner = unsafe { f(0, hdrvr, DRV_OPEN, lp1, lp2) };
            if inner == 0 {
                return 0;
            }
            Instance::Wine(inner as usize)
        }
    };
    let id = {
        let mut n = NEXT.lock().unwrap_or_else(|e| e.into_inner());
        let id = *n;
        *n = if *n >= SESSION - 1 { 1 } else { *n + 1 };
        id
    };
    INSTANCES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push((id, Arc::new(inst)));
    id as isize
}

fn close(id: usize, hdrvr: isize) -> isize {
    let inst = {
        let mut v = INSTANCES.lock().unwrap_or_else(|e| e.into_inner());
        v.iter().position(|(i, _)| *i == id).map(|k| v.remove(k).1)
    };
    if let Some(inst) = inst
        && let Instance::Wine(inner) = *inst
        && let Some(f) = wine()
    {
        // SAFETY: Wine's instance being closed
        unsafe { f(inner, hdrvr, DRV_CLOSE, 0, 0) };
    }
    1
}

/// Reads the callback window of a PARMS block (every block starts with it).
///
/// # Safety
/// `p` is null or points at an MCI PARMS block.
unsafe fn callback(p: isize) -> Hwnd {
    if p == 0 {
        0
    } else {
        // SAFETY: the caller guarantees a non-null p points at a PARMS block, whose first
        // field is the pointer-sized dwCallback.
        unsafe { *(p as *const usize) }
    }
}

fn command(dev: u32, d: &mut Device<WaveOut>, msg: u32, flags: u32, p: isize) -> u32 {
    // a block is needed for a notification and for every message that reads or writes one
    let needs_block = flags & mci::NOTIFY != 0
        || matches!(msg, MCI_STATUS | MCI_INFO | MCI_GETDEVCAPS | MCI_SET)
        || (msg == MCI_PLAY && flags & (mci::FROM | mci::TO) != 0)
        || (msg == MCI_SEEK && flags & mci::TO != 0)
        || (msg == MCI_OPEN_DRIVER && flags & mci::OPEN_ELEMENT != 0);
    if p == 0 && needs_block {
        return mci::ERR_NULL_PARAMETER_BLOCK;
    }
    // SAFETY: p is null or the PARMS block of `msg`
    let cb = unsafe { callback(p) };
    let r = match msg {
        MCI_OPEN_DRIVER => {
            // SAFETY: MCI_OPEN_PARMSW; the element is a string unless MCI_OPEN_ELEMENT_ID
            let e = (p != 0 && flags & mci::OPEN_ELEMENT_ID == 0)
                .then(|| unsafe { wide((*(p as *const OpenParms)).element, 260) })
                .flatten();
            d.open(flags, e, cb)
        }
        MCI_CLOSE_DRIVER => d.close(flags, cb),
        MCI_PLAY => {
            let (from, to) = if p == 0 {
                (0, 0)
            } else {
                // SAFETY: MCI_PLAY_PARMS
                unsafe {
                    (
                        (*(p as *const PlayParms)).from,
                        (*(p as *const PlayParms)).to,
                    )
                }
            };
            d.play(flags, from, to, cb)
        }
        MCI_SEEK => {
            let to = if p == 0 {
                0
            } else {
                // SAFETY: for MCI_SEEK a non-null p is the app's MCI_SEEK_PARMS (MCI contract).
                unsafe { (*(p as *const SeekParms)).to }
            };
            d.seek(flags, to, cb)
        }
        MCI_STOP => d.stop(flags, cb),
        MCI_PAUSE => d.pause(flags, cb),
        MCI_RESUME => d.resume(flags, cb),
        MCI_STATUS => {
            let s = p as *mut StatusParms;
            // SAFETY: MCI_STATUS_PARMS
            let (item, track) = unsafe { ((*s).item, (*s).track) };
            match d.status(flags, item, track, cb) {
                Ok((v, f)) => {
                    // SAFETY: as above
                    unsafe { (*s).ret = v as usize };
                    f
                }
                Err(e) => e,
            }
        }
        MCI_GETDEVCAPS => {
            let s = p as *mut CapsParms;
            // SAFETY: MCI_GETDEVCAPS_PARMS
            match d.caps(flags, unsafe { (*s).item }, cb) {
                Ok((v, f)) => {
                    // SAFETY: as above
                    unsafe { (*s).ret = v };
                    f
                }
                Err(e) => e,
            }
        }
        MCI_SET => {
            let s = p as *const SetParms;
            // SAFETY: MCI_SET_PARMS
            let (tf, audio) = unsafe { ((*s).time_format, (*s).audio) };
            d.set(flags, tf, audio, cb)
        }
        MCI_INFO => {
            let s = p as *const InfoParms;
            // SAFETY: MCI_INFO_PARMSW
            let (buf, size) = unsafe { ((*s).ret, (*s).size as usize) };
            if buf.is_null() || size == 0 {
                return mci::ERR_PARAM_OVERFLOW;
            }
            match d.info(flags, cb) {
                Ok(text) => {
                    let w: Vec<u16> = text.encode_utf16().collect();
                    let n = w.len().min(size - 1);
                    // SAFETY: the caller's buffer of `size` units
                    unsafe {
                        std::ptr::copy_nonoverlapping(w.as_ptr(), buf, n);
                        *buf.add(n) = 0;
                    }
                    if n < w.len() {
                        mci::ERR_PARAM_OVERFLOW
                    } else {
                        0
                    }
                }
                Err(e) => e,
            }
        }
        MCI_RECORD | MCI_SAVE | MCI_LOAD => mci::ERR_UNSUPPORTED_FUNCTION,
        _ => mci::ERR_UNRECOGNIZED_COMMAND,
    };
    for (h, status) in d.out.drain(..) {
        out::notify(h, dev, status);
    }
    r
}

/// The driver entry point winmm calls (OpenDriver / SendDriverMessage).
///
/// # Safety
/// Called by winmm with a message and the parameters that message documents.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn DriverProc(
    id: usize,
    hdrvr: isize,
    msg: u32,
    lp1: isize,
    lp2: isize,
) -> isize {
    match msg {
        DRV_LOAD | DRV_ENABLE | DRV_DISABLE | DRV_FREE => 1,
        DRV_OPEN => open(hdrvr, lp1, lp2),
        DRV_CLOSE => close(id, hdrvr),
        DRV_QUERYCONFIGURE | DRV_CONFIGURE => 0,
        m if m >= DRV_MCI_FIRST => match find(id).as_deref() {
            Some(Instance::Wine(inner)) => match wine() {
                // SAFETY: Wine's instance, with winmm's parameters
                Some(f) => unsafe { f(*inner, hdrvr, msg, lp1, lp2) },
                None => MCIERR_INVALID_DEVICE_ID as isize,
            },
            Some(Instance::Ours { dev, device }) => {
                let mut d = device.lock().unwrap_or_else(|e| e.into_inner());
                command(*dev, &mut d, msg, lp1 as u32, lp2) as isize
            }
            None => MCIERR_INVALID_DEVICE_ID as isize,
        },
        _ => 0,
    }
}

// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-wic/LICENSE)
//! Large JPEGs on the host's hardware decoder (docs/designs/wic-rust.md §6):
//! Apple ImageIO's JPEG block, reached through the engine's media gate (`vmmmedia.dll`'s
//! `vmm_media_call`, one Wine unix call; the native side is a separate library loaded at run
//! time, never linked: the licence boundary of mfplat-rust.md §10). Calls are stateless, so any
//! number of threads decode at once.
//!
//! Taken only when it wins (measured per face, §6, [`HwGate::for_face`]): a frame in the face's size window and entropy range, a
//! sequential (not progressive) colour file (gray stays with zune-jpeg), the hardware present (IOKit AppleJPEGDriver),
//! and on native faces only once the hardware session is warm (the first hardware decode in a
//! process costs 40-70 ms more; a background warm-up pays it while zune-jpeg decodes). Anything
//! else, or any ImageIO failure, leaves the frame to zune-jpeg (and that one's failures to Wine).
//!
//! HEIF (§7): the same gate decodes the primary image of HEIC files
//! (`IMAGE_HEIF`, 32-bit BGRA), the only decoder this module has for them; no size gate, no
//! warm-up wait (there is no software path to wait on).
//!
//! Switches: VMMATE_WIC_HEIF=0 no HEIF class at all; VMMATE_WIC_IMAGEIO=0 JPEG hardware path off; VMMATE_WIC_IMAGEIO_MIN=<pixels> replaces the gate by "from
//! this many pixels, any size and content" (0: every file, for A/B runs); VMMATE_WIC_IMAGEIO_TRACE=1 prints each decision to stderr.

use crate::codec::jpeg::HwGate;
use std::io::Write as _;
use std::sync::OnceLock;
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows_core::{s, w};

/// The media gate's call header (crates/vmmate-media/src/abi.rs `Call`).
#[repr(C)]
#[derive(Default)]
struct Call {
    code: u32,
    status: i32,
    handle: u64,
    params: u64,
}

/// IMAGE_CAPS (abi.rs `ImageCaps`).
#[repr(C)]
#[derive(Default)]
struct Caps {
    version: u32,
    flags: u32,
}

/// IMAGE_DECODE (abi.rs `ImageDecode`): pointer fields are u64 on every face.
#[repr(C)]
#[derive(Default)]
struct Decode {
    version: u32,
    kind: u32,
    src: u64,
    src_len: u64,
    dst: u64,
    dst_len: u64,
    stride: u64,
    width: u32,
    height: u32,
    format: u32,
    flags: u32,
}

const _: () =
    assert!(size_of::<Call>() == 24 && size_of::<Caps>() == 8 && size_of::<Decode>() == 64);

const IMAGE_CAPS: u32 = 22;
const IMAGE_DECODE: u32 = 23;
const IMAGE_HW_JPEG: u32 = 1;
/// The native library decodes `IMAGE_HEIF` (abi.rs `IMAGE_DECODES_HEIF`; libraries before lane
/// wic-heif2 lack the bit and the primary-item / 10-bit handling).
const IMAGE_DECODES_HEIF: u32 = 8;
const IMAGE_JPEG: u32 = 0;
const IMAGE_HEIF: u32 = 1;
const IMAGE_BGRA32: u32 = 2;
const IMAGE_BGR24: u32 = 0;
const IMAGE_GRAY8: u32 = 1;
const IMAGE_WHEN_WARM: u32 = 1;
const IMAGE_VERSION: u32 = 1;
const OK: i32 = 0;

/// Native faces wait for the warm-up (zune-jpeg meanwhile); the emulated face does not (a cold
/// ImageIO decode still beats emulated zune-jpeg).
const WHEN_WARM: bool = !cfg!(target_arch = "x86");

type CallFn = unsafe extern "C" fn(call: *mut Call) -> u32;

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

fn trace() -> bool {
    static T: OnceLock<bool> = OnceLock::new();
    *T.get_or_init(|| env("VMMATE_WIC_IMAGEIO_TRACE").is_some_and(|v| v == "1"))
}

/// This process's gate (None: the path is off).
fn gate() -> Option<HwGate> {
    static M: OnceLock<Option<HwGate>> = OnceLock::new();
    *M.get_or_init(|| {
        if env("VMMATE_WIC_IMAGEIO").is_some_and(|v| v == "0") {
            return None;
        }
        Some(
            env("VMMATE_WIC_IMAGEIO_MIN")
                .and_then(|v| v.trim().parse().ok())
                .map_or(HwGate::for_face(), HwGate::from),
        )
    })
}

/// The JPEG gate, if the engine has it and its native library has the JPEG hardware.
fn entry() -> Option<CallFn> {
    media().and_then(|(f, flags)| (flags & IMAGE_HW_JPEG != 0).then_some(f))
}

/// The media gate and its IMAGE_CAPS flags, if the engine's native library answers IMAGE_CAPS
/// (looked up on first use: vmmmedia.dll is not loaded for files that never need it).
fn media() -> Option<(CallFn, u32)> {
    static E: OnceLock<Option<(CallFn, u32)>> = OnceLock::new();
    *E.get_or_init(|| {
        // SAFETY: plain module/proc lookups; the signature is fixed by vmmmedia.spec
        let f = unsafe {
            let m = LoadLibraryW(w!("vmmmedia.dll")).ok()?;
            let p = GetProcAddress(m, s!("vmm_media_call"))?;
            std::mem::transmute::<unsafe extern "system" fn() -> isize, CallFn>(p)
        };
        let mut caps = Caps {
            version: IMAGE_VERSION,
            flags: 0,
        };
        let mut c = Call {
            code: IMAGE_CAPS,
            status: -1,
            handle: 0,
            params: (&raw mut caps) as usize as u64,
        };
        // SAFETY: c and caps live across the call; a library without IMAGE_CAPS answers
        // E_UNKNOWN_CALL (or the glue STATUS_NOT_SUPPORTED, leaving status as set)
        unsafe { f(&mut c) };
        let ok = c.status == OK;
        if trace() {
            let _ = writeln!(
                std::io::stderr(),
                "vmmate-wic: imageio caps status {} flags {:#x}",
                c.status,
                caps.flags
            );
        }
        ok.then_some((f, caps.flags))
    })
}

/// [`crate::codec::jpeg::Hw`]: ImageIO's decode of a large sequential JPEG into `out`.
fn decode(
    bytes: &[u8],
    width: u32,
    height: u32,
    gray: bool,
    out: &mut [u8],
    stride: usize,
) -> bool {
    let Some(gate) = gate() else {
        return false;
    };
    // gray files stay with zune-jpeg: one channel, no chroma upsampling or colour conversion, and
    // ImageIO's path measured slower there (1600x1200: 9.4 ms wall against 6.7)
    if gray || !gate.takes(width, height, bytes.len()) {
        return false;
    }
    let Some(f) = entry() else {
        return false;
    };
    let mut d = Decode {
        version: IMAGE_VERSION,
        kind: IMAGE_JPEG,
        src: bytes.as_ptr() as usize as u64,
        src_len: bytes.len() as u64,
        dst: out.as_mut_ptr() as usize as u64,
        dst_len: out.len() as u64,
        stride: stride as u64,
        width,
        height,
        format: if gray { IMAGE_GRAY8 } else { IMAGE_BGR24 },
        flags: if WHEN_WARM { IMAGE_WHEN_WARM } else { 0 },
    };
    let mut c = Call {
        code: IMAGE_DECODE,
        status: -1,
        handle: 0,
        params: (&raw mut d) as usize as u64,
    };
    // SAFETY: bytes (read) and out (written, within dst_len) are borrowed for the call; the native
    // side writes nothing else and keeps no reference after it returns
    unsafe { f(&mut c) };
    if trace() {
        let _ = writeln!(
            std::io::stderr(),
            "vmmate-wic: imageio {width}x{height} gray={gray} status {}",
            c.status
        );
    }
    c.status == OK
}

/// [`crate::codec::heif::Hw`]: ImageIO's decode of a HEIF file's primary image into `out`.
fn decode_heif(bytes: &[u8], width: u32, height: u32, out: &mut [u8], stride: usize) -> bool {
    let Some((f, _)) = media() else {
        return false;
    };
    let mut d = Decode {
        version: IMAGE_VERSION,
        kind: IMAGE_HEIF,
        src: bytes.as_ptr() as usize as u64,
        src_len: bytes.len() as u64,
        dst: out.as_mut_ptr() as usize as u64,
        dst_len: out.len() as u64,
        stride: stride as u64,
        width,
        height,
        format: IMAGE_BGRA32,
        flags: 0,
    };
    let mut c = Call {
        code: IMAGE_DECODE,
        status: -1,
        handle: 0,
        params: (&raw mut d) as usize as u64,
    };
    // SAFETY: as in `decode`: both buffers borrowed for the call, nothing kept after it
    unsafe { f(&mut c) };
    if trace() {
        let _ = writeln!(
            std::io::stderr(),
            "vmmate-wic: imageio heif {width}x{height} status {}",
            c.status
        );
    }
    c.status == OK
}

/// Whether the HEIF class is on (VMMATE_WIC_HEIF=0: off, as a Wine without one).
pub(crate) fn heif_on() -> bool {
    static H: OnceLock<bool> = OnceLock::new();
    *H.get_or_init(|| !super::guard_only() && !env("VMMATE_WIC_HEIF").is_some_and(|v| v == "0"))
}

/// Whether the engine's media library decodes HEIF (loads vmmmedia.dll on first use: called only
/// for HEIF files, the HEIF class and the once-per-prefix registration).
pub(crate) fn heif_ready() -> bool {
    media().is_some_and(|(_, flags)| flags & IMAGE_DECODES_HEIF != 0)
}

/// Installs the hardware paths into the JPEG and HEIF decoders (once; cheap after the first
/// call). Nothing is loaded here: the media gate is looked up at the first decode that needs it.
pub(crate) fn install() {
    static I: OnceLock<()> = OnceLock::new();
    I.get_or_init(|| {
        if gate().is_some() {
            crate::codec::jpeg::set_hw(decode);
        }
        if heif_on() {
            crate::codec::heif::set_hw(decode_heif);
            crate::codec::heif::set_ready(heif_ready);
        }
    });
}

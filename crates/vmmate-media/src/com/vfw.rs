//! A Video for Windows decompressor for planar 4:2:0 YUV ('I420', 'IYUV'), the job Windows'
//! iyuv_32.dll does: it is how DirectShow's AVI Decompressor (and AVIFile/MCI players) turn an
//! uncompressed I420 AVI stream into RGB for the video renderer, which takes RGB only. Wine has
//! no such codec. Written from the Video Compression Manager documentation (DriverProc, the ICM_
//! messages, ICINFO, ICDECOMPRESS). The checks and the conversion are `crate::vfwcodec`
//! (host-tested and fuzzed); this is the entry point.
//!
//! The controller registers it as `vidc.I420` / `vidc.IYUV` = vmmate_media.dll under
//! HKLM\Software\Microsoft\Windows NT\CurrentVersion\Drivers32 (both views) of an environment.
//!
//! Every header comes from the calling application: a frame is read only up to the input's
//! biSizeImage (the AVI Decompressor sets it to the sample's length) and written only up to the
//! output size its header describes (VfW's contract for the output buffer).

use crate::vfwcodec::{self, Bih, FOURCC_IYUV, ICERR_BADFORMAT, ICERR_OK, input_ok, pair_ok};
use std::ffi::c_void;

const DRV_LOAD: u32 = 1;
const DRV_ENABLE: u32 = 2;
const DRV_OPEN: u32 = 3;
const DRV_CLOSE: u32 = 4;
const DRV_DISABLE: u32 = 5;
const DRV_FREE: u32 = 6;
const DRV_QUERYCONFIGURE: u32 = 8;

const ICM_USER: u32 = 0x4000;
const ICM_RESERVED: u32 = 0x5000;
const ICM_GETSTATE: u32 = ICM_RESERVED;
const ICM_SETSTATE: u32 = ICM_RESERVED + 1;
const ICM_GETINFO: u32 = ICM_RESERVED + 2;
const ICM_DECOMPRESS_GET_FORMAT: u32 = ICM_USER + 10;
const ICM_DECOMPRESS_QUERY: u32 = ICM_USER + 11;
const ICM_DECOMPRESS_BEGIN: u32 = ICM_USER + 12;
const ICM_DECOMPRESS: u32 = ICM_USER + 13;
const ICM_DECOMPRESS_END: u32 = ICM_USER + 14;

const ICERR_UNSUPPORTED: isize = -1;
const ICERR_BADPARAM: isize = -6;

const ICTYPE_VIDEO: u32 = u32::from_le_bytes(*b"vidc");
const ICDECOMPRESS_HURRYUP: u32 = 0x8000_0000;
const VIDCF_FASTTEMPORALD: u32 = 0x0080;

#[repr(C)]
struct IcOpen {
    size: u32,
    fcc_type: u32,
    fcc_handler: u32,
    version: u32,
    flags: u32,
    error: isize,
    reserved1: *mut c_void,
    reserved2: *mut c_void,
    dn_dev_node: u32,
}

#[repr(C)]
struct IcInfo {
    size: u32,
    fcc_type: u32,
    fcc_handler: u32,
    flags: u32,
    version: u32,
    version_icm: u32,
    name: [u16; 16],
    description: [u16; 128],
    driver: [u16; 128],
}

#[repr(C)]
struct IcDecompress {
    flags: u32,
    bi_input: *const u8,
    input: *const u8,
    bi_output: *const u8,
    output: *mut u8,
    ckid: u32,
}

/// The id DRV_OPEN returns (non-zero; there is no per-instance state).
const INSTANCE: isize = 0x4952_5559;

/// Reads a BITMAPINFOHEADER the caller passed (None for null or a short one).
///
/// # Safety
/// `p` is null or points at a BITMAPINFOHEADER (40 bytes).
unsafe fn bih(p: *const u8) -> Option<Bih> {
    if p.is_null() {
        return None;
    }
    // SAFETY: per the contract; biSize first, so a shorter header (BITMAPCOREHEADER) is never
    // read past its own 12 bytes
    unsafe {
        let size = u32::from_le_bytes(std::slice::from_raw_parts(p, 4).try_into().ok()?);
        if size < 40 {
            return None;
        }
        Bih::parse(std::slice::from_raw_parts(p, 40))
    }
}

/// # Safety
/// `d` is null or a valid ICDECOMPRESS whose buffers are as its headers describe.
unsafe fn decompress(d: *const IcDecompress) -> isize {
    // SAFETY: per the contract; the plan bounds every slice by the headers' own sizes.
    unsafe {
        if d.is_null() {
            return ICERR_BADPARAM;
        }
        let d = &*d;
        let (Some(i), Some(o)) = (bih(d.bi_input), bih(d.bi_output)) else {
            return ICERR_BADFORMAT;
        };
        let p = match vfwcodec::plan(&i, &o) {
            Ok(p) => p,
            Err(e) => return e,
        };
        if d.flags & ICDECOMPRESS_HURRYUP != 0 {
            return ICERR_OK;
        }
        if d.input.is_null() || d.output.is_null() {
            return ICERR_BADPARAM;
        }
        let src = std::slice::from_raw_parts(d.input, p.in_len);
        let dst = std::slice::from_raw_parts_mut(d.output, p.out_len);
        vfwcodec::decode(&p, src, dst)
    }
}

fn copy_w(dst: &mut [u16], s: &str) {
    let n = dst.len() - 1;
    for (d, c) in dst.iter_mut().zip(s.encode_utf16().take(n)) {
        *d = c;
    }
}

/// The Video Compression Manager's entry point.
///
/// # Safety
/// Called by msvfw32 with the documented arguments for each message.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn DriverProc(
    id: usize,
    _drv: *mut c_void,
    msg: u32,
    p1: isize,
    p2: isize,
) -> isize {
    // SAFETY: per the message contracts; each pointer is null-checked.
    unsafe {
        match msg {
            DRV_LOAD | DRV_ENABLE | DRV_DISABLE | DRV_FREE => 1,
            DRV_OPEN => {
                let open = p2 as *const IcOpen;
                if !open.is_null() && (*open).fcc_type != ICTYPE_VIDEO && (*open).fcc_type != 0 {
                    return 0;
                }
                INSTANCE
            }
            DRV_CLOSE => 1,
            DRV_QUERYCONFIGURE => 0,
            _ if id == 0 => ICERR_UNSUPPORTED,
            ICM_GETSTATE | ICM_SETSTATE => 0,
            ICM_GETINFO => {
                let info = p1 as *mut IcInfo;
                if info.is_null() || (p2 as usize) < size_of::<IcInfo>() {
                    return 0;
                }
                std::ptr::write_bytes(info, 0, 1);
                let i = &mut *info;
                i.size = size_of::<IcInfo>() as u32;
                i.fcc_type = ICTYPE_VIDEO;
                i.fcc_handler = FOURCC_IYUV;
                i.flags = VIDCF_FASTTEMPORALD;
                i.version = 1;
                i.version_icm = 0x0104;
                copy_w(&mut i.name, "IYUV");
                copy_w(&mut i.description, "vmmate I420/IYUV decoder");
                size_of::<IcInfo>() as isize
            }
            ICM_DECOMPRESS_QUERY => {
                let Some(i) = bih(p1 as *const u8) else {
                    return ICERR_BADFORMAT;
                };
                if p2 == 0 {
                    return if input_ok(&i) {
                        ICERR_OK
                    } else {
                        ICERR_BADFORMAT
                    };
                }
                match bih(p2 as *const u8) {
                    Some(o) if pair_ok(&i, &o) => ICERR_OK,
                    _ => ICERR_BADFORMAT,
                }
            }
            ICM_DECOMPRESS_GET_FORMAT => {
                let Some(i) = bih(p1 as *const u8) else {
                    return ICERR_BADFORMAT;
                };
                if !input_ok(&i) {
                    return ICERR_BADFORMAT;
                }
                let out = p2 as *mut u8;
                if out.is_null() {
                    return 40;
                }
                // 24-bit bottom-up RGB, as iyuv_32 suggests
                let stride = crate::color::Format::Rgb24.min_stride(i.width as usize);
                let mut b = [0u8; 40];
                b[0..4].copy_from_slice(&40u32.to_le_bytes());
                b[4..8].copy_from_slice(&i.width.to_le_bytes());
                b[8..12].copy_from_slice(&i.height.to_le_bytes());
                b[12..14].copy_from_slice(&1u16.to_le_bytes());
                b[14..16].copy_from_slice(&24u16.to_le_bytes());
                b[20..24].copy_from_slice(&((stride * i.height as usize) as u32).to_le_bytes());
                std::ptr::copy_nonoverlapping(b.as_ptr(), out, 40);
                ICERR_OK
            }
            ICM_DECOMPRESS_BEGIN => match (bih(p1 as *const u8), bih(p2 as *const u8)) {
                (Some(i), Some(o)) if pair_ok(&i, &o) => ICERR_OK,
                _ => ICERR_BADFORMAT,
            },
            ICM_DECOMPRESS => decompress(p1 as *const IcDecompress),
            ICM_DECOMPRESS_END => ICERR_OK,
            _ => ICERR_UNSUPPORTED,
        }
    }
}

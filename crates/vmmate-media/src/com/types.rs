//! Media type helpers (IMFMediaType attribute plumbing) for the decoder classes.

use crate::convert::Layout;
use windows::Win32::Foundation::SIZE;
use windows::Win32::Media::MediaFoundation::*;
use windows_core::{GUID, Result};

/// The H.264 decoder's output subtypes in Windows' order, with the frame layout each uses.
pub const H264_OUTPUTS: [(GUID, Layout); 5] = [
    (MFVideoFormat_NV12, Layout::Nv12),
    (MFVideoFormat_YV12, Layout::Yv12),
    (MFVideoFormat_IYUV, Layout::Iyuv),
    (MFVideoFormat_I420, Layout::Iyuv),
    (MFVideoFormat_YUY2, Layout::Yuy2),
];

pub fn layout_of(subtype: &GUID) -> Option<Layout> {
    H264_OUTPUTS
        .iter()
        .find(|(g, _)| g == subtype)
        .map(|(_, l)| *l)
}

pub fn ratio(a: &IMFAttributes, key: &GUID) -> Option<(u32, u32)> {
    // SAFETY: COM call on a live interface.
    let v = unsafe { a.GetUINT64(key) }.ok()?;
    Some(((v >> 32) as u32, v as u32))
}

pub fn set_ratio(a: &IMFAttributes, key: &GUID, n: u32, d: u32) -> Result<()> {
    // SAFETY: COM call on a live interface.
    unsafe { a.SetUINT64(key, ((n as u64) << 32) | d as u64) }
}

pub fn guid(a: &IMFAttributes, key: &GUID) -> Option<GUID> {
    // SAFETY: COM call on a live interface.
    unsafe { a.GetGUID(key) }.ok()
}

pub fn u32_of(a: &IMFAttributes, key: &GUID) -> Option<u32> {
    // SAFETY: COM call on a live interface.
    unsafe { a.GetUINT32(key) }.ok()
}

/// A copy of `t` with exactly its items (what Get*CurrentType returns).
pub fn copy(t: &IMFMediaType) -> Result<IMFMediaType> {
    // SAFETY: COM calls on live interfaces.
    unsafe {
        let n = MFCreateMediaType()?;
        t.CopyAllItems(&n)?;
        Ok(n)
    }
}

/// What the decoder's output types describe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Geometry {
    /// Frame size: whole macroblocks once the stream is known, else the input type's size.
    pub width: u32,
    pub height: u32,
    /// The visible area (x, y, width, height) once the stream is known.
    pub aperture: Option<(u32, u32, u32, u32)>,
    pub sar: (u32, u32),
    /// Nominal range, YUV matrix, primaries and transfer as MF enums, when the stream says.
    pub colour: Option<(u32, u32, u32, u32)>,
}

impl Default for Geometry {
    fn default() -> Self {
        Geometry {
            width: 1920,
            height: 1088,
            aperture: None,
            sar: (1, 1),
            colour: None,
        }
    }
}

fn area(x: u32, y: u32, w: u32, h: u32) -> MFVideoArea {
    MFVideoArea {
        OffsetX: MFOffset {
            fract: 0,
            value: x as i16,
        },
        OffsetY: MFOffset {
            fract: 0,
            value: y as i16,
        },
        Area: SIZE {
            cx: w as i32,
            cy: h as i32,
        },
    }
}

/// An output type of the H.264 decoder for `subtype`.
pub fn video_output(
    subtype: &GUID,
    layout: Layout,
    g: &Geometry,
    rate: (u32, u32),
) -> Result<IMFMediaType> {
    // SAFETY: COM calls on a new media type.
    unsafe {
        let t = MFCreateMediaType()?;
        t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        t.SetGUID(&MF_MT_SUBTYPE, subtype)?;
        set_ratio(&t, &MF_MT_PIXEL_ASPECT_RATIO, g.sar.0, g.sar.1)?;
        set_ratio(&t, &MF_MT_FRAME_RATE, rate.0, rate.1)?;
        let stride = layout.min_pitch(g.width as usize) as u32;
        t.SetUINT32(&MF_MT_DEFAULT_STRIDE, stride)?;
        t.SetUINT32(
            &MF_MT_INTERLACE_MODE,
            MFVideoInterlace_MixedInterlaceOrProgressive.0 as u32,
        )?;
        t.SetUINT32(&MF_MT_FIXED_SIZE_SAMPLES, 1)?;
        t.SetUINT32(&MF_MT_ALL_SAMPLES_INDEPENDENT, 1)?;
        set_ratio(&t, &MF_MT_FRAME_SIZE, g.width, g.height)?;
        t.SetUINT32(
            &MF_MT_SAMPLE_SIZE,
            layout.frame_bytes(stride as usize, g.height as usize) as u32,
        )?;
        t.SetUINT32(&MF_MT_VIDEO_ROTATION, 0)?;
        if let Some((x, y, w, h)) = g.aperture {
            let a = area(x, y, w, h);
            let bytes = std::slice::from_raw_parts(
                &a as *const MFVideoArea as *const u8,
                size_of::<MFVideoArea>(),
            );
            t.SetBlob(&MF_MT_MINIMUM_DISPLAY_APERTURE, bytes)?;
            t.SetBlob(&MF_MT_GEOMETRIC_APERTURE, bytes)?;
            t.SetBlob(&MF_MT_PAN_SCAN_APERTURE, bytes)?;
        }
        if let Some((range, matrix, primaries, transfer)) = g.colour {
            t.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, range)?;
            if matrix != 0 {
                t.SetUINT32(&MF_MT_YUV_MATRIX, matrix)?;
            }
            if primaries != 0 {
                t.SetUINT32(&MF_MT_VIDEO_PRIMARIES, primaries)?;
            }
            if transfer != 0 {
                t.SetUINT32(&MF_MT_TRANSFER_FUNCTION, transfer)?;
            }
        }
        Ok(t)
    }
}

/// An input type with just the major type and subtype (GetInputAvailableType).
pub fn bare(major: &GUID, subtype: &GUID) -> Result<IMFMediaType> {
    // SAFETY: COM calls on a new media type.
    unsafe {
        let t = MFCreateMediaType()?;
        t.SetGUID(&MF_MT_MAJOR_TYPE, major)?;
        t.SetGUID(&MF_MT_SUBTYPE, subtype)?;
        Ok(t)
    }
}

/// H.264 VUI colour description (Tables E-3..E-5) as Media Foundation enums: (nominal range,
/// YUV matrix, primaries, transfer function), 0 where unknown.
pub fn mf_colour(
    full_range: bool,
    primaries: u32,
    transfer: u32,
    matrix: u32,
) -> (u32, u32, u32, u32) {
    let range = if full_range {
        MFNominalRange_0_255.0
    } else {
        MFNominalRange_16_235.0
    } as u32;
    let matrix = match matrix {
        1 => MFVideoTransferMatrix_BT709.0,
        5 | 6 => MFVideoTransferMatrix_BT601.0,
        7 => MFVideoTransferMatrix_SMPTE240M.0,
        9 | 10 => MFVideoTransferMatrix_BT2020_10.0,
        _ => 0,
    } as u32;
    let primaries = match primaries {
        1 => MFVideoPrimaries_BT709.0,
        4 => MFVideoPrimaries_BT470_2_SysM.0,
        5 => MFVideoPrimaries_BT470_2_SysBG.0,
        6 => MFVideoPrimaries_SMPTE170M.0,
        7 => MFVideoPrimaries_SMPTE240M.0,
        9 => MFVideoPrimaries_BT2020.0,
        _ => 0,
    } as u32;
    let transfer = match transfer {
        1 | 6 | 14 | 15 => MFVideoTransFunc_709.0,
        4 => MFVideoTransFunc_22.0,
        5 => MFVideoTransFunc_28.0,
        7 => MFVideoTransFunc_240M.0,
        8 => MFVideoTransFunc_10.0,
        13 => MFVideoTransFunc_sRGB.0,
        16 => MFVideoTransFunc_2084.0,
        18 => MFVideoTransFunc_HLG.0,
        _ => 0,
    } as u32;
    (range, matrix, primaries, transfer)
}

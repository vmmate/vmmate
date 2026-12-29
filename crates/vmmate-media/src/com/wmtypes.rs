//! Media types of the Windows Media decoder classes (`CLSID_CWMADecMediaObject`,
//! `CLSID_CWMVDecMediaObject`): the subtype lists in Windows' orders, and the conversions between
//! their two faces' type descriptions (Media Foundation `IMFMediaType`, DirectX Media Object
//! `DMO_MEDIA_TYPE` with a WAVEFORMATEX or VIDEOINFOHEADER) and one internal description of each
//! stream. Written from Microsoft's documentation of those structures and the decoders' type
//! lists; Wine's mf transform tests are the behavioural oracle.

use crate::abi::ffdec;
use crate::color::{self, Format};
use windows::Win32::Foundation::{E_OUTOFMEMORY, S_OK};
use windows::Win32::Media::DxMediaObjects::DMO_MEDIA_TYPE;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::CoTaskMemAlloc;
use windows_core::{GUID, HRESULT};

use super::types;

pub const CLSID_WMA_DECODER: GUID = GUID::from_u128(0x2eeb4adf_4578_4d10_bca7_bb955f56320a);
pub const CLSID_WMV_DECODER: GUID = GUID::from_u128(0x82d353df_90bd_4382_8bc2_3f6192b76e34);

/// A FourCC or WAVE_FORMAT tag as a media subtype.
pub const fn fourcc(tag: u32) -> GUID {
    GUID::from_values(tag, 0, 0x10, [0x80, 0, 0, 0xaa, 0, 0x38, 0x9b, 0x71])
}

const fn d3dfmt_dmo(fmt: u32) -> GUID {
    GUID::from_values(
        fmt,
        0x524f,
        0x11ce,
        [0x9f, 0x53, 0x00, 0x20, 0xaf, 0x0b, 0xa7, 0x70],
    )
}

const fn tag(s: &[u8; 4]) -> u32 {
    u32::from_le_bytes(*s)
}

// ---- audio ----

/// WMA v1, v2 (WMAudioV8), Pro (WMAudioV9), Lossless: MFT inputs, DMO inputs and available types.
pub const WMA_INPUTS: [GUID; 4] = [fourcc(0x160), fourcc(0x161), fourcc(0x162), fourcc(0x163)];
pub const WMA_MFT_OUTPUTS: [GUID; 2] = [MFAudioFormat_PCM, MFAudioFormat_Float];
/// The largest frame the decoders produce, in samples per channel (WMA v1/v2: 2048; Pro and
/// Lossless: up to 8192 at high rates).
pub fn wma_frame_samples(subtype: &GUID) -> u32 {
    if *subtype == fourcc(0x162) || *subtype == fourcc(0x163) {
        8192
    } else {
        2048
    }
}

pub fn wma_codec(subtype: &GUID) -> Option<u32> {
    match subtype.data1 {
        0x160 if *subtype == fourcc(0x160) => Some(ffdec::WMAV1),
        0x161 if *subtype == fourcc(0x161) => Some(ffdec::WMAV2),
        0x162 if *subtype == fourcc(0x162) => Some(ffdec::WMAPRO),
        // the FFmpeg subset's decoder (no published specification for one of our own)
        0x163 if *subtype == fourcc(0x163) && crate::gaps() => Some(ffdec::WMALOSSLESS),
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct AudioIn {
    pub subtype: GUID,
    pub channels: u32,
    pub rate: u32,
    pub block_align: u32,
    pub avg_bytes: u32,
    pub bits: u32,
    /// The codec's private data (the WAVEFORMATEX extra bytes, MF_MT_USER_DATA).
    pub extra: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AudioOut {
    pub float: bool,
    pub channels: u32,
    pub rate: u32,
}

impl AudioOut {
    pub fn bytes(&self) -> u32 {
        if self.float { 4 } else { 2 }
    }
    pub fn block(&self) -> u32 {
        self.bytes() * self.channels
    }
}

const MAX_EXTRA: usize = 64 << 10;
/// Largest packet (block alignment) taken, as the decoder entry bounds it.
const MAX_BLOCK_ALIGN: u32 = 1 << 20;
const MAX_CHANNELS: u32 = 8;
const MAX_RATE: u32 = 192_000;

// ---- video ----

/// Inputs as GetInputAvailableType and IMediaObject::GetInputType list them.
pub const WMV_INPUTS: [GUID; 2] = [MFVideoFormat_WMV1, MFVideoFormat_WMV2];
/// The MFT's registered inputs.
pub const WMV_MFT_REGISTERED: [GUID; 2] = [MFVideoFormat_WMV1, MFVideoFormat_WMV2];
/// The DMO's registered inputs.
pub const WMV_DMO_REGISTERED: [GUID; 2] = [MFVideoFormat_WMV1, MFVideoFormat_WMV2];

pub fn wmv_accepted(subtype: &GUID) -> bool {
    WMV_INPUTS.contains(subtype)
}

/// Microsoft's MPEG-4 Part 2 decoder (MP4SDecd.dll), its DMO and MFT faces (wmcodecdsp.idl).
/// Served under VMMATE_MEDIA_GAPS=1 only.
pub const CLSID_MPEG4_DECODER_DMO: GUID = GUID::from_u128(0x2a11bae2_fe6e_4249_864b_9e9ed6e8dbc2);
pub const CLSID_MPEG4_DECODER_MFT: GUID = GUID::from_u128(0x5686a0d9_fe39_409f_9dff_3fdbc849f9f5);
/// Its inputs, listed and registered in the documented order (MP4S deprecated, still taken).
pub const MPEG4_INPUTS: [GUID; 6] = [
    fourcc(tag(b"M4S2")),
    fourcc(tag(b"m4s2")),
    fourcc(tag(b"MP4V")),
    fourcc(tag(b"mp4v")),
    fourcc(tag(b"MP4S")),
    fourcc(tag(b"mp4s")),
];
/// The MFT face's outputs; the DMO face lists the WMV decoder's (`WMV_DMO_REGISTERED_OUT`).
pub const MPEG4_MFT_OUTPUTS: [GUID; 2] = [MFVideoFormat_NV12, MFVideoFormat_YV12];

pub fn mpeg4_accepted(subtype: &GUID) -> bool {
    MPEG4_INPUTS.contains(subtype)
}

pub fn wmv_codec(subtype: &GUID) -> Option<u32> {
    match subtype.data1 {
        x if x == tag(b"WMV1") => Some(ffdec::WMV1),
        x if x == tag(b"WMV2") => Some(ffdec::WMV2),
        _ => None,
    }
    .filter(|_| *subtype == fourcc(subtype.data1))
}

/// The FFmpeg subset's codec for a Windows Media or MPEG-4 Part 2 video input subtype.
pub fn video_codec(subtype: &GUID) -> Option<u32> {
    wmv_codec(subtype).or_else(|| mpeg4_accepted(subtype).then_some(ffdec::MPEG4))
}

/// One output format: its Media Foundation and DirectShow subtypes, the layout the colour
/// converter writes (None: listed but not produced), bits per pixel and BITMAPINFOHEADER
/// compression.
pub struct VideoFormat {
    pub mf: GUID,
    pub dmo: GUID,
    pub format: Option<Format>,
    pub bpp: u16,
    pub compression: u32,
}

const BI_RGB: u32 = 0;
const BI_BITFIELDS: u32 = 3;

/// The outputs in the available-type order.
pub const WMV_OUTPUTS: [VideoFormat; 13] = [
    VideoFormat {
        mf: MFVideoFormat_NV12,
        dmo: MFVideoFormat_NV12,
        format: Some(Format::Nv12),
        bpp: 12,
        compression: tag(b"NV12"),
    },
    VideoFormat {
        mf: MFVideoFormat_YV12,
        dmo: MFVideoFormat_YV12,
        format: Some(Format::Yv12),
        bpp: 12,
        compression: tag(b"YV12"),
    },
    VideoFormat {
        mf: MFVideoFormat_IYUV,
        dmo: MFVideoFormat_IYUV,
        format: Some(Format::I420),
        bpp: 12,
        compression: tag(b"IYUV"),
    },
    VideoFormat {
        mf: MFVideoFormat_I420,
        dmo: MFVideoFormat_I420,
        format: Some(Format::I420),
        bpp: 12,
        compression: tag(b"I420"),
    },
    VideoFormat {
        mf: MFVideoFormat_YUY2,
        dmo: MFVideoFormat_YUY2,
        format: Some(Format::Yuy2),
        bpp: 16,
        compression: tag(b"YUY2"),
    },
    VideoFormat {
        mf: MFVideoFormat_UYVY,
        dmo: MFVideoFormat_UYVY,
        format: Some(Format::Uyvy),
        bpp: 16,
        compression: tag(b"UYVY"),
    },
    VideoFormat {
        mf: MFVideoFormat_YVYU,
        dmo: MFVideoFormat_YVYU,
        format: Some(Format::Yvyu),
        bpp: 16,
        compression: tag(b"YVYU"),
    },
    VideoFormat {
        mf: MFVideoFormat_NV11,
        dmo: MFVideoFormat_NV11,
        format: Some(Format::Nv11),
        bpp: 12,
        compression: tag(b"NV11"),
    },
    VideoFormat {
        mf: MFVideoFormat_RGB32,
        dmo: MEDIASUBTYPE_RGB32,
        format: Some(Format::Rgb32),
        bpp: 32,
        compression: BI_RGB,
    },
    VideoFormat {
        mf: MFVideoFormat_RGB24,
        dmo: MEDIASUBTYPE_RGB24,
        format: Some(Format::Rgb24),
        bpp: 24,
        compression: BI_RGB,
    },
    VideoFormat {
        mf: MFVideoFormat_RGB565,
        dmo: MEDIASUBTYPE_RGB565,
        format: Some(Format::Rgb565),
        bpp: 16,
        compression: BI_BITFIELDS,
    },
    VideoFormat {
        mf: MFVideoFormat_RGB555,
        dmo: MEDIASUBTYPE_RGB555,
        format: Some(Format::Rgb555),
        bpp: 16,
        compression: BI_RGB,
    },
    VideoFormat {
        mf: MFVideoFormat_RGB8,
        dmo: MEDIASUBTYPE_RGB8,
        format: None,
        bpp: 8,
        compression: BI_RGB,
    },
];

/// The MFT's and the DMO's registered outputs (RGB under D3DFMT-based subtypes for the MFT).
pub const WMV_MFT_REGISTERED_OUT: [GUID; 11] = [
    MFVideoFormat_YV12,
    MFVideoFormat_YUY2,
    MFVideoFormat_UYVY,
    MFVideoFormat_YVYU,
    MFVideoFormat_NV11,
    MFVideoFormat_NV12,
    d3dfmt_dmo(22),
    d3dfmt_dmo(20),
    d3dfmt_dmo(23),
    d3dfmt_dmo(24),
    d3dfmt_dmo(41),
];
pub const WMV_DMO_REGISTERED_OUT: [GUID; 11] = [
    MFVideoFormat_YV12,
    MFVideoFormat_YUY2,
    MFVideoFormat_UYVY,
    MFVideoFormat_YVYU,
    MFVideoFormat_NV11,
    MFVideoFormat_NV12,
    MEDIASUBTYPE_RGB32,
    MEDIASUBTYPE_RGB24,
    MEDIASUBTYPE_RGB565,
    MEDIASUBTYPE_RGB555,
    MEDIASUBTYPE_RGB8,
];

impl VideoFormat {
    /// The default (minimum) stride.
    pub fn stride(&self, width: u32) -> u32 {
        match self.format {
            Some(f) => f.min_stride(width as usize) as u32,
            None => width.div_ceil(4) * 4,
        }
    }
    /// Bytes of a frame (MFCalculateImageSize).
    pub fn frame_bytes(&self, width: u32, height: u32) -> u32 {
        match self.format {
            Some(f) => f.frame_size(width as usize, height as usize) as u32,
            None => self.stride(width) * height,
        }
    }
    fn is_rgb(&self) -> bool {
        self.format.is_none_or(|f| f.is_rgb())
    }
}

const MAX_INPUT_SIDE: u32 = 4096;

#[derive(Debug, Clone, PartialEq)]
pub struct VideoIn {
    pub subtype: GUID,
    pub width: u32,
    pub height: u32,
    /// 100 ns per frame, 0 when unknown.
    pub frame_time: i64,
    pub extra: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VideoOut {
    /// Index into WMV_OUTPUTS.
    pub index: usize,
    pub width: u32,
    pub height: u32,
    /// Rows bottom-up (RGB with a negative stride, or a DirectShow RGB type with a positive
    /// height).
    pub bottom_up: bool,
    /// Stride as the type gave it (MF_MT_DEFAULT_STRIDE), when it did.
    pub given_stride: Option<i32>,
    pub frame_time: i64,
}

impl VideoOut {
    pub fn fmt(&self) -> &'static VideoFormat {
        &WMV_OUTPUTS[self.index]
    }
    pub fn frame_bytes(&self) -> u32 {
        self.fmt().frame_bytes(self.width, self.height)
    }
}

// ---- Media Foundation types ----

fn blob(t: &IMFMediaType, key: &GUID) -> Option<Vec<u8>> {
    // SAFETY: COM calls into a buffer of the reported size.
    unsafe {
        let n = t.GetBlobSize(key).ok()? as usize;
        if n > MAX_EXTRA {
            return None;
        }
        let mut v = vec![0u8; n];
        t.GetBlob(key, &mut v, None).ok()?;
        Some(v)
    }
}

fn has(t: &IMFMediaType, key: &GUID) -> bool {
    // SAFETY: COM call on a live interface.
    unsafe { t.GetItemType(key) }.is_ok()
}

pub fn audio_in_from_mf(t: &IMFMediaType) -> Result<AudioIn, HRESULT> {
    let bad = MF_E_INVALIDMEDIATYPE;
    if types::guid(t, &MF_MT_MAJOR_TYPE) != Some(MFMediaType_Audio) {
        return Err(bad);
    }
    let subtype = types::guid(t, &MF_MT_SUBTYPE)
        .filter(|s| WMA_INPUTS.contains(s))
        .ok_or(bad)?;
    let extra = blob(t, &MF_MT_USER_DATA).ok_or(bad)?;
    let block_align = types::u32_of(t, &MF_MT_AUDIO_BLOCK_ALIGNMENT)
        .filter(|&b| b > 0 && b <= MAX_BLOCK_ALIGN)
        .ok_or(bad)?;
    let rate = types::u32_of(t, &MF_MT_AUDIO_SAMPLES_PER_SECOND)
        .filter(|&r| r > 0 && r <= MAX_RATE)
        .ok_or(bad)?;
    let channels = types::u32_of(t, &MF_MT_AUDIO_NUM_CHANNELS)
        .filter(|&c| c > 0 && c <= MAX_CHANNELS)
        .ok_or(bad)?;
    Ok(AudioIn {
        subtype,
        channels,
        rate,
        block_align,
        avg_bytes: types::u32_of(t, &MF_MT_AUDIO_AVG_BYTES_PER_SECOND).unwrap_or(0),
        bits: types::u32_of(t, &MF_MT_AUDIO_BITS_PER_SAMPLE).unwrap_or(16),
        extra,
    })
}

pub fn audio_out_from_mf(t: &IMFMediaType, input: &AudioIn) -> Result<AudioOut, HRESULT> {
    let bad = MF_E_INVALIDMEDIATYPE;
    if types::guid(t, &MF_MT_MAJOR_TYPE) != Some(MFMediaType_Audio) {
        return Err(bad);
    }
    let float = match types::guid(t, &MF_MT_SUBTYPE) {
        Some(g) if g == MFAudioFormat_Float => true,
        Some(g) if g == MFAudioFormat_PCM => false,
        _ => return Err(bad),
    };
    let out = AudioOut {
        float,
        channels: input.channels,
        rate: input.rate,
    };
    let want = [
        (MF_MT_AUDIO_NUM_CHANNELS, out.channels),
        (MF_MT_AUDIO_BITS_PER_SAMPLE, out.bytes() * 8),
        (MF_MT_AUDIO_SAMPLES_PER_SECOND, out.rate),
        (MF_MT_AUDIO_BLOCK_ALIGNMENT, out.block()),
        (MF_MT_AUDIO_AVG_BYTES_PER_SECOND, out.block() * out.rate),
    ];
    if want.iter().any(|(k, v)| types::u32_of(t, k) != Some(*v)) {
        return Err(bad);
    }
    Ok(out)
}

fn new_type(major: &GUID, subtype: &GUID) -> windows_core::Result<IMFMediaType> {
    types::bare(major, subtype)
}

pub fn mf_audio_input_available(index: u32) -> Option<windows_core::Result<IMFMediaType>> {
    let subtype = WMA_INPUTS.get(index as usize)?;
    Some(new_type(&MFMediaType_Audio, subtype).and_then(|t| {
        // SAFETY: COM call on the new type.
        unsafe { t.SetUINT32(&MF_MT_ALL_SAMPLES_INDEPENDENT, 1)? };
        Ok(t)
    }))
}

fn set_audio_out(t: &IMFMediaType, o: &AudioOut) -> windows_core::Result<()> {
    // SAFETY: COM calls on a live type.
    unsafe {
        t.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, o.bytes() * 8)?;
        t.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, o.channels)?;
        t.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, o.rate)?;
        t.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, o.block() * o.rate)?;
        t.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, o.block())?;
        t.SetUINT32(&MF_MT_ALL_SAMPLES_INDEPENDENT, 1)?;
        t.SetUINT32(&MF_MT_AUDIO_PREFER_WAVEFORMATEX, 1)
    }
}

/// Output types for an input: float, then 16-bit PCM.
pub fn mf_audio_output_available(
    input: &AudioIn,
    index: u32,
) -> Option<windows_core::Result<IMFMediaType>> {
    let float = match index {
        0 => true,
        1 => false,
        _ => return None,
    };
    let o = AudioOut {
        float,
        channels: input.channels,
        rate: input.rate,
    };
    let subtype = if float {
        MFAudioFormat_Float
    } else {
        MFAudioFormat_PCM
    };
    Some(new_type(&MFMediaType_Audio, &subtype).and_then(|t| {
        set_audio_out(&t, &o)?;
        // SAFETY: COM call on the new type.
        unsafe { t.SetUINT32(&MF_MT_FIXED_SIZE_SAMPLES, 1)? };
        Ok(t)
    }))
}

pub fn mf_audio_in(i: &AudioIn) -> windows_core::Result<IMFMediaType> {
    let t = new_type(&MFMediaType_Audio, &i.subtype)?;
    // SAFETY: COM calls on the new type.
    unsafe {
        t.SetBlob(&MF_MT_USER_DATA, &i.extra)?;
        t.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, i.block_align)?;
        t.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, i.rate)?;
        t.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, i.channels)?;
        t.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, i.avg_bytes)?;
        t.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, i.bits)?;
        t.SetUINT32(&MF_MT_AUDIO_PREFER_WAVEFORMATEX, 1)?;
    }
    Ok(t)
}

pub fn mf_audio_out(o: &AudioOut) -> windows_core::Result<IMFMediaType> {
    let subtype = if o.float {
        MFAudioFormat_Float
    } else {
        MFAudioFormat_PCM
    };
    let t = new_type(&MFMediaType_Audio, &subtype)?;
    set_audio_out(&t, o)?;
    Ok(t)
}

/// What GetInputCurrentType returns for a type the caller set: its items and the WAVEFORMATEX
/// preference.
pub fn mf_audio_in_current(set: &IMFMediaType) -> windows_core::Result<IMFMediaType> {
    let t = types::copy(set)?;
    // SAFETY: COM call on the copy.
    unsafe { t.SetUINT32(&MF_MT_AUDIO_PREFER_WAVEFORMATEX, 1)? };
    Ok(t)
}

pub fn mf_audio_out_current(set: &IMFMediaType) -> windows_core::Result<IMFMediaType> {
    let t = types::copy(set)?;
    // SAFETY: COM calls on the copy.
    unsafe {
        t.SetUINT32(&MF_MT_AUDIO_PREFER_WAVEFORMATEX, 1)?;
        t.SetUINT32(&MF_MT_ALL_SAMPLES_INDEPENDENT, 1)?;
    }
    Ok(t)
}

fn frame_time_of_rate(r: Option<(u32, u32)>) -> i64 {
    match r {
        Some((n, d)) if n > 0 && d > 0 => (10_000_000i64 * d as i64) / n as i64,
        _ => 0,
    }
}

pub fn video_in_from_mf(t: &IMFMediaType, accepted: fn(&GUID) -> bool) -> Result<VideoIn, HRESULT> {
    let bad = MF_E_INVALIDMEDIATYPE;
    if types::guid(t, &MF_MT_MAJOR_TYPE) != Some(MFMediaType_Video) {
        return Err(bad);
    }
    let subtype = types::guid(t, &MF_MT_SUBTYPE).filter(accepted).ok_or(bad)?;
    let (width, height) = types::ratio(t, &MF_MT_FRAME_SIZE)
        .filter(|&(w, h)| (1..=MAX_INPUT_SIDE).contains(&w) && (1..=MAX_INPUT_SIDE).contains(&h))
        .ok_or(bad)?;
    let extra = if has(t, &MF_MT_USER_DATA) {
        blob(t, &MF_MT_USER_DATA).ok_or(bad)?
    } else {
        vec![]
    };
    Ok(VideoIn {
        subtype,
        width,
        height,
        frame_time: frame_time_of_rate(types::ratio(t, &MF_MT_FRAME_RATE)),
        extra,
    })
}

pub fn video_out_from_mf(t: &IMFMediaType, input: &VideoIn) -> Result<VideoOut, HRESULT> {
    let bad = MF_E_INVALIDMEDIATYPE;
    if types::guid(t, &MF_MT_MAJOR_TYPE) != Some(MFMediaType_Video) {
        return Err(bad);
    }
    let subtype = types::guid(t, &MF_MT_SUBTYPE).ok_or(bad)?;
    let index = WMV_OUTPUTS
        .iter()
        .position(|f| f.mf == subtype && f.format.is_some())
        .ok_or(bad)?;
    let (width, height) = types::ratio(t, &MF_MT_FRAME_SIZE).ok_or(bad)?;
    let format = WMV_OUTPUTS[index].format.ok_or(bad)?;
    if !color::geometry_ok(
        format,
        width as usize,
        height as usize,
        format.min_stride(width as usize) as isize,
    ) {
        return Err(bad);
    }
    let given_stride = types::u32_of(t, &MF_MT_DEFAULT_STRIDE).map(|s| s as i32);
    Ok(VideoOut {
        index,
        width,
        height,
        bottom_up: format.is_rgb() && given_stride.is_some_and(|s| s < 0),
        given_stride,
        frame_time: input.frame_time,
    })
}

pub fn mf_video_input_available(
    inputs: &[GUID],
    index: u32,
) -> Option<windows_core::Result<IMFMediaType>> {
    inputs
        .get(index as usize)
        .map(|s| new_type(&MFMediaType_Video, s))
}

fn set_area(t: &IMFMediaType, key: &GUID, w: u32, h: u32) -> windows_core::Result<()> {
    let a = MFVideoArea {
        OffsetX: MFOffset { fract: 0, value: 0 },
        OffsetY: MFOffset { fract: 0, value: 0 },
        Area: windows::Win32::Foundation::SIZE {
            cx: w as i32,
            cy: h as i32,
        },
    };
    // SAFETY: the blob is the area's bytes.
    unsafe {
        let bytes = std::slice::from_raw_parts(
            &a as *const MFVideoArea as *const u8,
            size_of::<MFVideoArea>(),
        );
        t.SetBlob(key, bytes)
    }
}

fn rate_of_time(frame_time: i64) -> Option<(u32, u32)> {
    (frame_time > 0 && frame_time <= u32::MAX as i64).then_some((10_000_000, frame_time as u32))
}

pub fn mf_video_output_available(
    input: &VideoIn,
    index: u32,
) -> Option<windows_core::Result<IMFMediaType>> {
    let f = WMV_OUTPUTS.get(index as usize)?;
    let (w, h) = (input.width, input.height);
    Some(new_type(&MFMediaType_Video, &f.mf).and_then(|t| {
        types::set_ratio(&t, &MF_MT_FRAME_SIZE, w, h)?;
        // SAFETY: COM calls on the new type.
        unsafe {
            t.SetUINT32(&MF_MT_DEFAULT_STRIDE, f.stride(w))?;
            t.SetUINT32(&MF_MT_SAMPLE_SIZE, f.frame_bytes(w, h))?;
            set_area(&t, &MF_MT_GEOMETRIC_APERTURE, w, h)?;
            set_area(&t, &MF_MT_MINIMUM_DISPLAY_APERTURE, w, h)?;
            types::set_ratio(&t, &MF_MT_PIXEL_ASPECT_RATIO, 1, 1)?;
            t.SetUINT32(&MF_MT_ALL_SAMPLES_INDEPENDENT, 1)?;
            t.SetUINT32(&MF_MT_FIXED_SIZE_SAMPLES, 1)?;
            t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            if let Some((n, d)) = rate_of_time(input.frame_time) {
                types::set_ratio(&t, &MF_MT_FRAME_RATE, n, d)?;
            }
        }
        Ok(t)
    }))
}

pub fn mf_video_in(i: &VideoIn) -> windows_core::Result<IMFMediaType> {
    let t = new_type(&MFMediaType_Video, &i.subtype)?;
    types::set_ratio(&t, &MF_MT_FRAME_SIZE, i.width, i.height)?;
    types::set_ratio(&t, &MF_MT_PIXEL_ASPECT_RATIO, 1, 1)?;
    if let Some((n, d)) = rate_of_time(i.frame_time) {
        types::set_ratio(&t, &MF_MT_FRAME_RATE, n, d)?;
    }
    if !i.extra.is_empty() {
        // SAFETY: COM call on the new type.
        unsafe { t.SetBlob(&MF_MT_USER_DATA, &i.extra)? };
    }
    Ok(t)
}

pub fn mf_video_in_current(set: &IMFMediaType) -> windows_core::Result<IMFMediaType> {
    let t = types::copy(set)?;
    if !has(&t, &MF_MT_PIXEL_ASPECT_RATIO) {
        types::set_ratio(&t, &MF_MT_PIXEL_ASPECT_RATIO, 1, 1)?;
    }
    Ok(t)
}

/// The current output type: the caller's items (when it set it through this face) completed with
/// the stride, size and the attributes the decoder fixes.
pub fn mf_video_out(
    o: &VideoOut,
    set: Option<&IMFMediaType>,
) -> windows_core::Result<IMFMediaType> {
    let f = o.fmt();
    let t = match set {
        Some(s) => types::copy(s)?,
        None => {
            let t = new_type(&MFMediaType_Video, &f.mf)?;
            types::set_ratio(&t, &MF_MT_FRAME_SIZE, o.width, o.height)?;
            if let Some((n, d)) = rate_of_time(o.frame_time) {
                types::set_ratio(&t, &MF_MT_FRAME_RATE, n, d)?;
            }
            t
        }
    };
    let stride = f.stride(o.width) as i32;
    let stride = if o.bottom_up { -stride } else { stride };
    // SAFETY: COM calls on the type.
    unsafe {
        t.SetUINT32(&MF_MT_DEFAULT_STRIDE, stride as u32)?;
        t.SetUINT32(&MF_MT_SAMPLE_SIZE, o.frame_bytes())?;
        t.SetUINT32(&MF_MT_FIXED_SIZE_SAMPLES, 1)?;
        t.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
        types::set_ratio(&t, &MF_MT_PIXEL_ASPECT_RATIO, 1, 1)?;
        t.SetUINT32(&MF_MT_ALL_SAMPLES_INDEPENDENT, 1)?;
    }
    Ok(t)
}

// ---- DirectX Media Object types ----

/// An owned copy of a DMO_MEDIA_TYPE (its format block copied, pUnk dropped).
#[derive(Debug, Clone, PartialEq)]
pub struct DmoType {
    pub major: GUID,
    pub subtype: GUID,
    pub fixed: bool,
    pub temporal: bool,
    pub sample_size: u32,
    pub formattype: GUID,
    pub format: Vec<u8>,
}

/// Larger format blocks are refused (a VIDEOINFOHEADER with a palette is about 1 KB).
const MAX_FORMAT: u32 = 1 << 20;

impl DmoType {
    /// Copies the caller's type; None when its format block is implausibly large.
    ///
    /// # Safety
    /// `p` points to a DMO_MEDIA_TYPE whose pbFormat (when not null) holds cbFormat bytes.
    pub unsafe fn read(p: *const DMO_MEDIA_TYPE) -> Option<DmoType> {
        // SAFETY: the caller's structure, read field by field (pUnk is not touched).
        unsafe {
            let m = &*p;
            if m.cbFormat > MAX_FORMAT {
                return None;
            }
            let format = if m.pbFormat.is_null() || m.cbFormat == 0 {
                vec![]
            } else {
                std::slice::from_raw_parts(m.pbFormat, m.cbFormat as usize).to_vec()
            };
            Some(DmoType {
                major: m.majortype,
                subtype: m.subtype,
                fixed: m.bFixedSizeSamples.as_bool(),
                temporal: m.bTemporalCompression.as_bool(),
                sample_size: m.lSampleSize,
                formattype: m.formattype,
                format,
            })
        }
    }

    /// Fills the caller's DMO_MEDIA_TYPE (its format block from CoTaskMemAlloc, which
    /// MoFreeMediaType frees).
    ///
    /// # Safety
    /// `out` is writable.
    pub unsafe fn write(&self, out: *mut DMO_MEDIA_TYPE) -> HRESULT {
        let mut pb = std::ptr::null_mut::<u8>();
        if !self.format.is_empty() {
            // SAFETY: a fresh allocation of the block's size, filled below.
            unsafe {
                pb = CoTaskMemAlloc(self.format.len()) as *mut u8;
                if pb.is_null() {
                    return E_OUTOFMEMORY;
                }
                std::ptr::copy_nonoverlapping(self.format.as_ptr(), pb, self.format.len());
            }
        }
        let m = DMO_MEDIA_TYPE {
            majortype: self.major,
            subtype: self.subtype,
            bFixedSizeSamples: self.fixed.into(),
            bTemporalCompression: self.temporal.into(),
            lSampleSize: self.sample_size,
            formattype: self.formattype,
            pUnk: std::mem::ManuallyDrop::new(None),
            cbFormat: self.format.len() as u32,
            pbFormat: pb,
        };
        // SAFETY: out is writable; whatever it held is the caller's to have freed.
        unsafe { std::ptr::write(out, m) };
        S_OK
    }

    fn bare(major: GUID, subtype: GUID, temporal: bool) -> DmoType {
        DmoType {
            major,
            subtype,
            fixed: false,
            temporal,
            sample_size: 0,
            formattype: GUID::zeroed(),
            format: vec![],
        }
    }
}

fn u16_at(b: &[u8], o: usize) -> u32 {
    u16::from_le_bytes([b[o], b[o + 1]]) as u32
}
fn u32_at(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
}
fn i64_at(b: &[u8], o: usize) -> i64 {
    i64::from_le_bytes(b[o..o + 8].try_into().unwrap())
}

pub(crate) const WFX_LEN: usize = 18;

pub(crate) fn wfx(
    tag: u16,
    channels: u32,
    rate: u32,
    avg: u32,
    block: u32,
    bits: u32,
    extra: &[u8],
) -> Vec<u8> {
    let mut v = Vec::with_capacity(WFX_LEN + extra.len());
    v.extend_from_slice(&tag.to_le_bytes());
    v.extend_from_slice(&(channels as u16).to_le_bytes());
    v.extend_from_slice(&rate.to_le_bytes());
    v.extend_from_slice(&avg.to_le_bytes());
    v.extend_from_slice(&(block as u16).to_le_bytes());
    v.extend_from_slice(&(bits as u16).to_le_bytes());
    v.extend_from_slice(&(extra.len() as u16).to_le_bytes());
    v.extend_from_slice(extra);
    v
}

pub fn dmo_audio_input_available(index: u32) -> Option<DmoType> {
    WMA_INPUTS
        .get(index as usize)
        .map(|s| DmoType::bare(MEDIATYPE_Audio, *s, false))
}

/// A WMA input from a DMO type (DMO_E_TYPE_NOT_ACCEPTED as None).
pub fn audio_in_from_dmo(d: &DmoType) -> Option<AudioIn> {
    if d.major != MEDIATYPE_Audio
        || !WMA_INPUTS.contains(&d.subtype)
        || d.formattype != FORMAT_WaveFormatEx
        || d.format.len() < WFX_LEN
    {
        return None;
    }
    let f = &d.format;
    let channels = u16_at(f, 2);
    let rate = u32_at(f, 4);
    let block_align = u16_at(f, 12);
    if !(1..=MAX_CHANNELS).contains(&channels)
        || !(1..=MAX_RATE).contains(&rate)
        || block_align == 0
        || block_align > MAX_BLOCK_ALIGN
    {
        return None;
    }
    let cb = (u16_at(f, 16) as usize)
        .min(f.len() - WFX_LEN)
        .min(MAX_EXTRA);
    Some(AudioIn {
        subtype: d.subtype,
        channels,
        rate,
        block_align,
        avg_bytes: u32_at(f, 8),
        bits: u16_at(f, 14),
        extra: f[WFX_LEN..WFX_LEN + cb].to_vec(),
    })
}

/// The shape of a DMO output type (float, channels, rate), before it is matched to the input.
pub fn audio_out_shape_from_dmo(d: &DmoType) -> Option<AudioOut> {
    let float = if d.subtype == MEDIASUBTYPE_IEEE_FLOAT {
        true
    } else if d.subtype == MEDIASUBTYPE_PCM {
        false
    } else {
        return None;
    };
    if d.major != MEDIATYPE_Audio || d.formattype != FORMAT_WaveFormatEx || d.format.len() < WFX_LEN
    {
        return None;
    }
    let f = &d.format;
    let o = AudioOut {
        float,
        channels: u16_at(f, 2),
        rate: u32_at(f, 4),
    };
    (u16_at(f, 14) == o.bytes() * 8 && o.channels > 0).then_some(o)
}

pub fn dmo_audio_in(i: &AudioIn) -> DmoType {
    DmoType {
        major: MEDIATYPE_Audio,
        subtype: i.subtype,
        fixed: true,
        temporal: false,
        sample_size: 0,
        formattype: FORMAT_WaveFormatEx,
        format: wfx(
            i.subtype.data1 as u16,
            i.channels,
            i.rate,
            i.avg_bytes,
            i.block_align,
            i.bits,
            &i.extra,
        ),
    }
}

pub fn dmo_audio_out(o: &AudioOut) -> DmoType {
    DmoType {
        major: MEDIATYPE_Audio,
        subtype: if o.float {
            MEDIASUBTYPE_IEEE_FLOAT
        } else {
            MEDIASUBTYPE_PCM
        },
        fixed: true,
        temporal: false,
        sample_size: 0,
        formattype: FORMAT_WaveFormatEx,
        format: wfx(
            if o.float { 3 } else { 1 },
            o.channels,
            o.rate,
            o.block() * o.rate,
            o.block(),
            o.bytes() * 8,
            &[],
        ),
    }
}

/// VIDEOINFOHEADER: rcSource, rcTarget, dwBitRate, dwBitErrorRate, AvgTimePerFrame, then the
/// BITMAPINFOHEADER at 48.
pub(crate) const VIH_LEN: usize = 88;
pub(crate) const BMI: usize = 48;

#[allow(clippy::too_many_arguments)]
pub(crate) fn vih(
    width: u32,
    height: i32,
    frame_time: i64,
    bpp: u16,
    compression: u32,
    size: u32,
    clr_used: u32,
    extra: &[u8],
) -> Vec<u8> {
    let mut v = vec![0u8; VIH_LEN];
    let h = height.unsigned_abs();
    for r in [0usize, 16] {
        v[r + 8..r + 12].copy_from_slice(&width.to_le_bytes());
        v[r + 12..r + 16].copy_from_slice(&h.to_le_bytes());
    }
    v[40..48].copy_from_slice(&frame_time.to_le_bytes());
    v[BMI..BMI + 4].copy_from_slice(&40u32.to_le_bytes());
    v[BMI + 4..BMI + 8].copy_from_slice(&width.to_le_bytes());
    v[BMI + 8..BMI + 12].copy_from_slice(&height.to_le_bytes());
    v[BMI + 12..BMI + 14].copy_from_slice(&1u16.to_le_bytes());
    v[BMI + 14..BMI + 16].copy_from_slice(&bpp.to_le_bytes());
    v[BMI + 16..BMI + 20].copy_from_slice(&compression.to_le_bytes());
    v[BMI + 20..BMI + 24].copy_from_slice(&size.to_le_bytes());
    v[BMI + 32..BMI + 36].copy_from_slice(&clr_used.to_le_bytes());
    v[BMI + 36..BMI + 40].copy_from_slice(&clr_used.to_le_bytes());
    v.extend_from_slice(extra);
    v
}

pub fn dmo_video_input_available(inputs: &[GUID], index: u32) -> Option<DmoType> {
    inputs
        .get(index as usize)
        .map(|s| DmoType::bare(MEDIATYPE_Video, *s, true))
}

/// A WMV or MPEG-4 Part 2 input from a DMO type (DMO_E_TYPE_NOT_ACCEPTED as None).
pub fn video_in_from_dmo(d: &DmoType, accepted: fn(&GUID) -> bool) -> Option<VideoIn> {
    if d.major != MEDIATYPE_Video
        || !accepted(&d.subtype)
        || d.formattype != FORMAT_VideoInfo
        || d.format.len() < VIH_LEN
    {
        return None;
    }
    let f = &d.format;
    let bi_size = u32_at(f, BMI) as usize;
    let width = u32_at(f, BMI + 4) as i32;
    let height = u32_at(f, BMI + 8) as i32;
    if bi_size < 40 || bi_size > f.len() - BMI || u32_at(f, BMI + 16) == 0 {
        return None;
    }
    if !(1..=MAX_INPUT_SIDE as i32).contains(&width)
        || height == 0
        || height.unsigned_abs() > MAX_INPUT_SIDE
    {
        return None;
    }
    Some(VideoIn {
        subtype: d.subtype,
        width: width as u32,
        height: height.unsigned_abs(),
        frame_time: i64_at(f, 40).max(0),
        extra: f[VIH_LEN..].iter().copied().take(MAX_EXTRA).collect(),
    })
}

pub fn video_out_from_dmo(d: &DmoType, input: &VideoIn) -> Option<VideoOut> {
    if d.major != MEDIATYPE_Video || d.formattype != FORMAT_VideoInfo || d.format.len() < VIH_LEN {
        return None;
    }
    let index = WMV_OUTPUTS.iter().position(|f| f.dmo == d.subtype)?;
    let format = WMV_OUTPUTS[index].format?;
    let f = &d.format;
    let width = u32_at(f, BMI + 4) as i32;
    let height = u32_at(f, BMI + 8) as i32;
    if width <= 0 || height == 0 {
        return None;
    }
    let (w, h) = (width as u32, height.unsigned_abs());
    if !color::geometry_ok(
        format,
        w as usize,
        h as usize,
        format.min_stride(w as usize) as isize,
    ) {
        return None;
    }
    let frame_time = i64_at(f, 40);
    Some(VideoOut {
        index,
        width: w,
        height: h,
        bottom_up: format.is_rgb() && height > 0,
        given_stride: None,
        frame_time: if frame_time > 0 {
            frame_time
        } else {
            input.frame_time
        },
    })
}

fn video_format_extra(f: &VideoFormat) -> (Vec<u8>, u32) {
    if f.dmo == MEDIASUBTYPE_RGB565 {
        let mut m = vec![];
        for mask in [0xf800u32, 0x07e0, 0x001f] {
            m.extend_from_slice(&mask.to_le_bytes());
        }
        (m, 0)
    } else if f.dmo == MEDIASUBTYPE_RGB8 {
        (vec![0u8; 1024], 226)
    } else {
        (vec![], 0)
    }
}

pub(crate) fn dmo_video(f: &VideoFormat, w: u32, h: i32, frame_time: i64) -> DmoType {
    let size = f.frame_bytes(w, h.unsigned_abs());
    let (extra, clr) = video_format_extra(f);
    DmoType {
        major: MEDIATYPE_Video,
        subtype: f.dmo,
        fixed: true,
        temporal: false,
        sample_size: size,
        formattype: FORMAT_VideoInfo,
        format: vih(w, h, frame_time, f.bpp, f.compression, size, clr, &extra),
    }
}

pub fn dmo_video_output_available(input: &VideoIn, index: u32) -> Option<DmoType> {
    let f = WMV_OUTPUTS.get(index as usize)?;
    Some(dmo_video(
        f,
        input.width,
        input.height as i32,
        input.frame_time,
    ))
}

pub fn dmo_video_out(o: &VideoOut) -> DmoType {
    let f = o.fmt();
    let h = o.height as i32;
    // DirectShow RGB: a positive height is bottom-up.
    let h = if f.is_rgb() && !o.bottom_up { -h } else { h };
    dmo_video(f, o.width, h, o.frame_time)
}

pub fn dmo_video_in(i: &VideoIn) -> DmoType {
    DmoType {
        major: MEDIATYPE_Video,
        subtype: i.subtype,
        fixed: false,
        temporal: true,
        sample_size: 0,
        formattype: FORMAT_VideoInfo,
        format: vih(
            i.width,
            i.height as i32,
            i.frame_time,
            0,
            i.subtype.data1,
            0,
            0,
            &i.extra,
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn video_info_round_trips() {
        let i = VideoIn {
            subtype: MFVideoFormat_WMV2,
            width: 320,
            height: 240,
            frame_time: 400_000,
            extra: vec![1, 2, 3, 4],
        };
        let d = dmo_video_in(&i);
        assert_eq!(video_in_from_dmo(&d, wmv_accepted), Some(i.clone()));
        let mut bad = d.clone();
        bad.format.truncate(VIH_LEN - 1);
        assert_eq!(video_in_from_dmo(&bad, wmv_accepted), None);
        let mut big = d.clone();
        big.format[BMI + 4..BMI + 8].copy_from_slice(&4097u32.to_le_bytes());
        assert_eq!(video_in_from_dmo(&big, wmv_accepted), None);
        let mut bisize = d;
        bisize.format[BMI..BMI + 4].copy_from_slice(&0xdeadbeefu32.to_le_bytes());
        assert_eq!(video_in_from_dmo(&bisize, wmv_accepted), None);
    }

    #[test]
    fn wave_format_round_trips() {
        let i = AudioIn {
            subtype: fourcc(0x161),
            channels: 2,
            rate: 22050,
            block_align: 1487,
            avg_bytes: 4003,
            bits: 16,
            extra: vec![0; 10],
        };
        assert_eq!(audio_in_from_dmo(&dmo_audio_in(&i)), Some(i.clone()));
        let o = AudioOut {
            float: false,
            channels: 2,
            rate: 22050,
        };
        assert_eq!(audio_out_shape_from_dmo(&dmo_audio_out(&o)), Some(o));
        // cbSize larger than the block: clipped
        let mut d = dmo_audio_in(&i);
        d.format[16..18].copy_from_slice(&0xffffu16.to_le_bytes());
        assert_eq!(audio_in_from_dmo(&d).unwrap().extra.len(), 10);
    }

    #[test]
    fn rgb_orientation_and_sizes() {
        let i = VideoIn {
            subtype: MFVideoFormat_WMV1,
            width: 96,
            height: 96,
            frame_time: 0,
            extra: vec![],
        };
        let rgb = dmo_video_output_available(&i, 8).unwrap();
        let o = video_out_from_dmo(&rgb, &i).unwrap();
        assert!(o.bottom_up);
        assert_eq!(o.frame_bytes(), 96 * 96 * 4);
        assert_eq!(dmo_video_out(&o), rgb);
        assert_eq!(WMV_OUTPUTS[0].frame_bytes(96, 96), 0x3600);
        assert_eq!(WMV_OUTPUTS[9].frame_bytes(95, 2), 288 * 2);
        assert_eq!(wmv_codec(&fourcc(tag(b"WVC1"))), None);
        assert_eq!(wmv_codec(&fourcc(tag(b"WMVP"))), None);
    }

    #[test]
    fn wmv3_and_vc1_are_refused() {
        let refused = [
            MFVideoFormat_WMV3,
            MFVideoFormat_WVC1,
            fourcc(tag(b"WMVA")),
            fourcc(tag(b"WMVP")),
            fourcc(tag(b"WVP2")),
            fourcc(tag(b"WMVR")),
            fourcc(tag(b"VC1S")),
            GUID::from_u128(0x7ce12ca9_bfbf_43d9_9d00_82b8ed54316b),
        ];
        for s in refused {
            assert_eq!(wmv_codec(&s), None);
            assert_eq!(video_codec(&s), None);
            assert!(!wmv_accepted(&s));
            assert!(!WMV_INPUTS.contains(&s));
            assert!(!WMV_MFT_REGISTERED.contains(&s));
            assert!(!WMV_DMO_REGISTERED.contains(&s));
            let d = dmo_video_in(&VideoIn {
                subtype: s,
                width: 320,
                height: 240,
                frame_time: 400_000,
                extra: vec![1, 2, 3, 4],
            });
            assert_eq!(video_in_from_dmo(&d, wmv_accepted), None);
        }
        assert_eq!(wmv_codec(&MFVideoFormat_WMV1), Some(ffdec::WMV1));
        assert_eq!(wmv_codec(&MFVideoFormat_WMV2), Some(ffdec::WMV2));
        assert_eq!(video_codec(&MFVideoFormat_WMV1), Some(ffdec::WMV1));
        assert_eq!(video_codec(&MFVideoFormat_WMV2), Some(ffdec::WMV2));
        assert!(wmv_accepted(&MFVideoFormat_WMV1));
        assert!(wmv_accepted(&MFVideoFormat_WMV2));
        assert_eq!(WMV_INPUTS, [MFVideoFormat_WMV1, MFVideoFormat_WMV2]);
        assert_eq!(WMV_MFT_REGISTERED, [MFVideoFormat_WMV1, MFVideoFormat_WMV2]);
        assert_eq!(WMV_DMO_REGISTERED, [MFVideoFormat_WMV1, MFVideoFormat_WMV2]);
    }

    #[test]
    fn mpeg4_inputs() {
        for s in MPEG4_INPUTS {
            assert_eq!(video_codec(&s), Some(ffdec::MPEG4));
            assert!(mpeg4_accepted(&s) && !wmv_accepted(&s));
        }
        assert_eq!(video_codec(&MFVideoFormat_WMV3), None);
        assert_eq!(video_codec(&MFVideoFormat_WMV2), Some(ffdec::WMV2));
        assert!(!mpeg4_accepted(&fourcc(tag(b"XVID"))));
        assert!(!mpeg4_accepted(&fourcc(tag(b"MP43"))));
        assert_eq!(video_codec(&fourcc(tag(b"MP42"))), None);
        let d = dmo_video_input_available(&MPEG4_INPUTS, 2).unwrap();
        assert_eq!(d.subtype, fourcc(tag(b"MP4V")));
        assert!(dmo_video_input_available(&MPEG4_INPUTS, 6).is_none());
        let i = VideoIn {
            subtype: fourcc(tag(b"M4S2")),
            width: 640,
            height: 480,
            frame_time: 333_667,
            extra: vec![0, 0, 1, 0xb0],
        };
        let d = dmo_video_in(&i);
        assert_eq!(video_in_from_dmo(&d, mpeg4_accepted), Some(i.clone()));
        assert_eq!(video_in_from_dmo(&d, wmv_accepted), None);
    }
}

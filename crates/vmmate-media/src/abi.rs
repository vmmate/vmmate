//! The call boundary between the Windows side (`vmmate_media.dll`, COM classes) and the native
//! side (VideoToolbox, in the engine's `vmmmedia.so`). The Windows side calls the engine glue's
//! `vmm_media_call(&Call)`, which makes one Wine unix call into [`crate::unix::dispatch`].
//!
//! Every structure is made of 32- and 64-bit fields with pointers widened to u64, so the same
//! layout serves 64-bit and 32-bit (WoW64) callers without thunks.

/// Call codes.
pub const CREATE_H264: u32 = 1;
pub const DESTROY: u32 = 2;
pub const PUSH: u32 = 3;
pub const DRAIN: u32 = 4;
pub const FLUSH: u32 = 5;
pub const SET_LOW_LATENCY: u32 = 6;
pub const PEEK: u32 = 7;
pub const POP: u32 = 8;
pub const STREAM_FORMAT: u32 = 9;
pub const CREATE_AAC: u32 = 10;
pub const AAC_DECODE: u32 = 11;
/// H.264 encoder: CREATE_H264_ENC, ENC_PUSH, ENC_PEEK, ENC_POP; DRAIN, FLUSH and DESTROY as for
/// decoders.
pub const CREATE_H264_ENC: u32 = 12;
pub const ENC_PUSH: u32 = 13;
pub const ENC_PEEK: u32 = 14;
pub const ENC_POP: u32 = 15;
/// ENC_SEQUENCE_HEADER: the parameter sets into an EncPop buffer (encodes a frame first on a
/// fresh encoder: use one made for the purpose).
pub const ENC_SEQUENCE_HEADER: u32 = 16;
/// PEEK_SURFACE: a reference to the next picture (zero copy), which stays queued: its IOSurface,
/// with one use of it taken (IOSurfaceIncrementUseCount: adopted by a successful D3D import,
/// else given back with RETURN_USE), and a frame handle that keeps the surface's pixel buffer
/// alive until RELEASE_FRAME
/// (`Call::params` holds the handle directly). The caller then removes the picture with POP and
/// a null destination, or, when it cannot use the surface, releases the handle and copies the
/// picture with POP as before. At most MAX_FRAMES handles are out at once.
pub const PEEK_SURFACE: u32 = 17;
pub const RELEASE_FRAME: u32 = 18;
/// RETURN_USE: gives back the surface use PEEK_SURFACE took for a frame handle (`Call::params`)
/// when the D3D import failed; a successful import adopts the use instead (the D3D lane's
/// contract: one use per import call). At most once per handle.
pub const RETURN_USE: u32 = 19;
/// FRAME_ADOPTED: the import adopted the frame's surface use (`Call::params`: the handle); a
/// later RETURN_USE for it is refused.
pub const FRAME_ADOPTED: u32 = 20;
pub const MAX_FRAMES: usize = 16;
/// CREATE_MPEG_VIDEO: an MPEG-1 or MPEG-2 video decoder ([`CreateMpeg`]); out `Call::handle`.
/// The handle then takes PUSH (one access unit: headers and one coded picture; display order
/// comes out), DRAIN, FLUSH, PEEK (time and `Format`: picture size in coded and crop sizes,
/// frame rate), POP (layouts NV12, YV12, I420, YUY2) and DESTROY. A native library without it
/// answers E_UNKNOWN_CALL and the DirectShow decoder is not created.
pub const CREATE_MPEG_VIDEO: u32 = 21;
/// CREATE_VIDEO: an HEVC, VP9 or AV1 decoder on VideoToolbox ([`CreateVideo`]); out
/// `Call::handle`. The handle takes the H.264 decoder's calls (PUSH: one sample, HEVC as Annex
/// B; DRAIN, FLUSH, SET_LOW_LATENCY, PEEK, STREAM_FORMAT, PEEK_SURFACE, POP, DESTROY), pictures
/// coming out in display order. E_UNSUPPORTED when this Mac cannot decode the codec (AV1 before
/// the M3); a native library without it answers E_UNKNOWN_CALL and the MFT is not created.
pub const CREATE_VIDEO: u32 = 25;
/// VIDEO_CAPS: [`VideoCaps`] for `codec` (no handle): whether a decoder can be made and is
/// hardware (the codec probe; the MFT registration is static).
pub const VIDEO_CAPS: u32 = 26;
/// [`CreateVideo::codec`] values (`vidcodec::VideoCodec`).
pub const VIDEO_HEVC: u32 = 1;
pub const VIDEO_VP9: u32 = 2;
pub const VIDEO_AV1: u32 = 3;
/// VP8 on the built-in decoder (crate::vp8dec), only under VMMATE_MEDIA_GAPS=1; its handle
/// answers the MPEG video handle's calls (PUSH, DRAIN, FLUSH, PEEK, STREAM_FORMAT, POP;
/// SET_LOW_LATENCY is accepted, PEEK_SURFACE is unsupported: pictures are copied).
pub const VIDEO_VP8: u32 = 4;
/// The largest configuration record CREATE_VIDEO takes.
pub const MAX_VIDEO_CONFIG: u64 = 4096;
/// CREATE_OPUS: an Opus decoder ([`CreateOpus`]); its handle takes AAC_DECODE (one packet per
/// call) and FLUSH like an AAC decoder's.
pub const CREATE_OPUS: u32 = 27;
/// The largest OpusHead CREATE_OPUS reads.
pub const MAX_OPUS_HEAD: u64 = 1024;
/// CREATE_VORBIS: a Vorbis decoder ([`CreateOpus`]'s layout: `head` is the Matroska
/// CodecPrivate, the three Xiph-laced headers); its handle takes AAC_DECODE (one packet per call,
/// the first after a FLUSH decodes to nothing) and FLUSH.
pub const CREATE_VORBIS: u32 = 28;
/// The largest CodecPrivate CREATE_VORBIS reads (`mkv::MAX_VORBIS_PRIVATE`).
pub const MAX_VORBIS_PRIVATE: u64 = crate::mkv::MAX_VORBIS_PRIVATE as u64;
/// Largest sequence header passed back (SPS and PPS are a few dozen bytes).
pub const MAX_SEQUENCE_HEADER: usize = 4096;

/// Still images through ImageIO (docs/designs/wic-rust.md §6): stateless calls
/// (no handle) the WIC module (vmmate-wic, LGPL) makes through the same gate. Its own copy of
/// these structures is `crates/vmmate-wic/src/com/hw.rs`; keep both in step (sizes asserted on
/// both sides). A native library without them answers E_UNKNOWN_CALL and WIC keeps its decoders.
/// IMAGE_CAPS: [`ImageCaps`].
pub const IMAGE_CAPS: u32 = 22;
/// IMAGE_DECODE: [`ImageDecode`]; E_NO_FRAME: not warm yet (IMAGE_WHEN_WARM), try again later.
pub const IMAGE_DECODE: u32 = 23;
/// IMAGE_INFO: [`ImageInfo`] (the frame's size and layout, nothing decoded).
pub const IMAGE_INFO: u32 = 24;
/// ImageCaps::flags: the media engine's JPEG block is present (IOKit AppleJPEGDriver).
pub const IMAGE_HW_JPEG: u32 = 1;
/// ImageCaps::flags: HEVC (HEIC) decodes in hardware (VTIsHardwareDecodeSupported).
pub const IMAGE_HW_HEVC: u32 = 2;
/// ImageCaps::flags: the hardware session is open (the first hardware decode in a process costs
/// 40-70 ms more; a background warm-up pays it, IMAGE_WHEN_WARM callers wait for it).
pub const IMAGE_WARM: u32 = 4;
/// ImageCaps::flags: this library decodes `IMAGE_HEIF` (the primary item, depth 8-16).
/// Always set; vmmate-wic keeps its HEIF class off without it (an older library).
pub const IMAGE_DECODES_HEIF: u32 = 8;
/// ImageDecode::kind / ImageInfo::kind.
pub const IMAGE_JPEG: u32 = 0;
pub const IMAGE_HEIF: u32 = 1;
/// ImageDecode::format: WIC's 24bppBGR, 8bppGray, 32bppBGRA (straight alpha).
pub const IMAGE_BGR24: u32 = 0;
pub const IMAGE_GRAY8: u32 = 1;
pub const IMAGE_BGRA32: u32 = 2;
/// ImageDecode::flags: decode only when the hardware session is warm (else E_NO_FRAME and the
/// warm-up starts in the background).
pub const IMAGE_WHEN_WARM: u32 = 1;
pub const IMAGE_VERSION: u32 = 1;

/// IMAGE_CAPS: in `version`; out `flags` (IMAGE_HW_*, IMAGE_WARM).
#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
pub struct ImageCaps {
    pub version: u32,
    pub flags: u32,
}

/// IMAGE_DECODE: the encoded file at `src` (`src_len` bytes) of `kind`, frame 0, into `dst`
/// (`dst_len` bytes, rows of `stride`, top-down) as `format`. `width` and `height` are what the
/// caller's own header parse found: ImageIO must agree or the call fails (E_UNSUPPORTED). No EXIF
/// orientation, no colour management (the decoded samples as stored, like WIC's decoders).
#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
pub struct ImageDecode {
    pub version: u32,
    pub kind: u32,
    pub src: u64,
    pub src_len: u64,
    pub dst: u64,
    pub dst_len: u64,
    pub stride: u64,
    pub width: u32,
    pub height: u32,
    pub format: u32,
    pub flags: u32,
}

/// IMAGE_INFO: in `version`, `kind`, `src`, `src_len`; out the frame's `width`, `height`, `frames`
/// (images in the file), `alpha` (1: has an alpha channel), `depth` (bits per sample), `gray`
/// (1: one colour channel).
#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
pub struct ImageInfo {
    pub version: u32,
    pub kind: u32,
    pub src: u64,
    pub src_len: u64,
    pub width: u32,
    pub height: u32,
    pub frames: u32,
    pub alpha: u32,
    pub depth: u32,
    pub gray: u32,
}

/// Encoder input layouts (`EncPush::layout`).
pub const ENC_NV12: u32 = 0;
pub const ENC_I420: u32 = 1;
pub const ENC_YV12: u32 = 2;
pub const ENC_YUY2: u32 = 3;

/// Status values (`Call::status`).
pub const OK: i32 = 0;
pub const E_UNSUPPORTED: i32 = 1;
pub const E_BACKEND: i32 = 2;
pub const E_ARGS: i32 = 3;
pub const E_NO_FRAME: i32 = 4;
pub const E_UNKNOWN_CALL: i32 = 5;

/// The ABI version the glue and both sides agree on (CREATE_H264 checks it).
pub const VERSION: u32 = 2;

/// One call. `params` points to the call's parameter structure (or is 0).
#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
pub struct Call {
    pub code: u32,
    pub status: i32,
    pub handle: u64,
    pub params: u64,
}

/// CREATE_H264: in `version`; out `Call::handle`.
#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
pub struct Create {
    pub version: u32,
    pub _pad: u32,
}

/// CREATE_MPEG_VIDEO: `mpeg2` 0 (MPEG-1) or 1 (MPEG-2).
#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
pub struct CreateMpeg {
    pub version: u32,
    pub mpeg2: u32,
}

/// CREATE_VIDEO: `codec` (VIDEO_*), the configuration record from MF_MT_USER_DATA (vpcC for
/// VP9 from MP4, av1C for AV1, which needs it; none for HEVC) and the type's frame size (0 when
/// unknown).
#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
pub struct CreateVideo {
    pub version: u32,
    pub codec: u32,
    pub config: u64,
    pub config_len: u64,
    pub width: u32,
    pub height: u32,
}

/// VIDEO_CAPS: in `codec`; out `decodes` (1 when CREATE_VIDEO can succeed for a stream of this
/// codec on this Mac) and `hardware`.
#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
pub struct VideoCaps {
    pub codec: u32,
    pub decodes: u32,
    pub hardware: u32,
    pub _pad: u32,
}

/// CREATE_AAC: an AAC decoder for the AudioSpecificConfig at `asc` producing `channels`
/// interleaved channels (the stream's, or 2 for a downmix) of `sample` (0 float32, 1 int16);
/// out `Call::handle`.
#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
pub struct CreateAac {
    pub version: u32,
    pub sample: u32,
    pub asc: u64,
    pub asc_len: u64,
    pub channels: u32,
    pub _pad: u32,
}

/// CREATE_OPUS: an Opus decoder for the identification header (OpusHead) at `head`, producing
/// `channels` (1 or 2) interleaved channels of `sample` (0 float32, 1 int16) at 48 kHz; out
/// `Call::handle`.
#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
pub struct CreateOpus {
    pub version: u32,
    pub sample: u32,
    pub head: u64,
    pub head_len: u64,
    pub channels: u32,
    pub _pad: u32,
}

/// AAC_DECODE: one raw access unit at `src` into `dst`; out `written` bytes.
#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
pub struct AacDecode {
    pub src: u64,
    pub src_len: u64,
    pub dst: u64,
    pub dst_len: u64,
    pub written: u64,
}

/// CREATE_H264_ENC: an H.264 encoder for `width` x `height` frames (even, at most
/// [`crate::vtenc::MAX_DIMENSION`]); `bitrate` bits/s and `gop` frames, 0 for the default; out
/// `Call::handle`.
#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
pub struct CreateEnc {
    pub version: u32,
    pub width: u32,
    pub height: u32,
    pub rate_num: u32,
    pub rate_den: u32,
    pub bitrate: u32,
    pub gop: u32,
    pub _pad: u32,
}

/// ENC_PUSH: one uncompressed frame at `data` (`len` bytes, rows of `stride` bytes, negative
/// for bottom-up) in `layout` (ENC_*), with its time and duration (100 ns).
#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
pub struct EncPush {
    pub data: u64,
    pub len: u64,
    pub stride: i64,
    pub time: i64,
    pub duration: i64,
    pub layout: u32,
    pub _pad: u32,
}

/// ENC_PEEK: out `available` (an encoded access unit is ready), its size, time and whether it
/// is a key frame; `queued` access units ready.
#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
pub struct EncPeek {
    pub available: u32,
    pub key: u32,
    pub len: u64,
    pub time: i64,
    pub duration: i64,
    pub queued: u32,
    pub _pad: u32,
}

/// ENC_POP: copies the next access unit into `dst` (`dst_len` bytes, at least its size) and
/// removes it; out `written`.
#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
pub struct EncPop {
    pub dst: u64,
    pub dst_len: u64,
    pub written: u64,
}

/// PUSH: Annex B bytes with the input sample's time (100 ns), if it has one.
#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
pub struct Push {
    pub data: u64,
    pub len: u64,
    pub time: i64,
    /// 0 when the sample has no duration.
    pub duration: i64,
    pub has_time: u32,
    pub _pad: u32,
}

/// SET_LOW_LATENCY: `Call::params` holds 0 or 1 directly (no structure).
/// The format of a picture (or of the stream's first SPS for STREAM_FORMAT).
#[repr(C)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Format {
    pub coded_width: u32,
    pub coded_height: u32,
    pub crop_x: u32,
    pub crop_y: u32,
    pub crop_width: u32,
    pub crop_height: u32,
    pub sar_num: u32,
    pub sar_den: u32,
    /// 0/0 when the stream does not say.
    pub rate_num: u32,
    pub rate_den: u32,
    pub full_range: u32,
    /// H.264 VUI colour_primaries, transfer_characteristics, matrix_coefficients; 2
    /// ("unspecified") when absent.
    pub primaries: u32,
    pub transfer: u32,
    pub matrix: u32,
    pub profile: u32,
    pub level: u32,
}

/// PEEK / STREAM_FORMAT: out `available` (PEEK: a picture is ready), its time and format.
#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
pub struct Peek {
    pub available: u32,
    pub has_time: u32,
    pub time: i64,
    /// 0 when the picture's input sample had no duration.
    pub duration: i64,
    /// Pictures ready (PEEK).
    pub queued: u32,
    /// In (PEEK): 1 waits for the access units being decoded when no picture is ready yet.
    pub wait: u32,
    pub format: Format,
}

/// PEEK_SURFACE: out the picture's IOSurfaceID, pixel format (FOURCC: '420v'/'420f' NV12), the
/// largest even size from (0, 0) an NV12 import of the surface can cover (both planes checked on
/// the native side), the visible rectangle, and the frame handle.
#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
pub struct PopSurface {
    pub frame: u64,
    pub surface: u32,
    pub fourcc: u32,
    pub width: u32,
    pub height: u32,
    pub crop_x: u32,
    pub crop_y: u32,
    pub crop_width: u32,
    pub crop_height: u32,
}

/// POP: writes the next picture into `dst` (a frame of `rows` lines at `pitch` in `layout`,
/// [`crate::convert::Layout`]), its visible area at (`x`, `y`); `dst` 0 drops the picture.
#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
pub struct Pop {
    pub dst: u64,
    pub dst_len: u64,
    pub layout: u32,
    pub pitch: u32,
    pub rows: u32,
    pub x: u32,
    pub y: u32,
    pub _pad: u32,
}

/// The WMV1/WMV2/MPEG-4 Part 2/WMA decoders of the engine's LGPL FFmpeg subset
/// (engine/media/ffdec.c, layout in engine/media/ffdec_abi.h): call codes the glue routes to it
/// instead of the native library.
pub mod ffdec {
    pub const VERSION: u32 = 1;
    pub const CREATE: u32 = 40;
    pub const DESTROY: u32 = 41;
    pub const PUSH: u32 = 42;
    pub const DRAIN: u32 = 43;
    pub const FLUSH: u32 = 44;
    pub const PEEK: u32 = 45;
    pub const POP: u32 = 46;

    pub const OK: i32 = 0;
    pub const E_UNSUPPORTED: i32 = 1;
    pub const E_BACKEND: i32 = 2;
    pub const E_ARGS: i32 = 3;
    pub const E_NO_FRAME: i32 = 4;
    pub const E_UNKNOWN: i32 = 5;
    pub const E_DATA: i32 = 6;
    pub const E_FULL: i32 = 7;

    // Codec numbers 3 and 4 are retired and must not be reused.
    pub const WMV1: u32 = 1;
    pub const WMV2: u32 = 2;
    /// MPEG-4 Part 2 (Simple and Advanced Simple Profile), under VMMATE_MEDIA_GAPS=1 only.
    pub const MPEG4: u32 = 5;
    pub const WMAV1: u32 = 10;
    pub const WMAV2: u32 = 11;
    pub const WMAPRO: u32 = 12;
    pub const WMALOSSLESS: u32 = 13;

    pub const NV12: u32 = 0;
    pub const I420: u32 = 1;
    pub const YV12: u32 = 2;

    /// CREATE: video (`width`, `height`) or audio (`channels`, `rate`, `block_align`, `bitrate`,
    /// producing `out_channels` interleaved channels of float when `out_float`, else int16);
    /// `extra` points to the codec's private data (`extra_len` <= 64 KB).
    #[repr(C)]
    #[derive(Debug, Default, Clone, Copy)]
    pub struct Create {
        pub version: u32,
        pub codec: u32,
        pub width: u32,
        pub height: u32,
        pub channels: u32,
        pub rate: u32,
        pub block_align: u32,
        pub bitrate: u32,
        pub out_channels: u32,
        pub out_float: u32,
        pub extra: u64,
        pub extra_len: u64,
    }

    /// PUSH: one packet; time and duration in 100 ns (duration 0: unknown).
    #[repr(C)]
    #[derive(Debug, Default, Clone, Copy)]
    pub struct Push {
        pub data: u64,
        pub len: u64,
        pub pts: i64,
        pub duration: i64,
        pub has_pts: u32,
        pub _pad: u32,
    }

    /// PEEK: the next decoded frame, if `available`.
    #[repr(C)]
    #[derive(Debug, Default, Clone, Copy)]
    pub struct Peek {
        pub available: u32,
        pub has_pts: u32,
        pub pts: i64,
        pub duration: i64,
        pub width: u32,
        pub height: u32,
        pub channels: u32,
        pub rate: u32,
        pub samples: u32,
        /// Video: the decoder delays pictures for B-frames (0 from glue older than C1).
        pub reorder: u32,
        pub bytes: u64,
    }

    /// POP: writes the frame into `dst` (video: `layout` at `pitch`, `rows` lines); `dst` 0
    /// drops it; out `written`.
    #[repr(C)]
    #[derive(Debug, Default, Clone, Copy)]
    pub struct Pop {
        pub dst: u64,
        pub dst_len: u64,
        pub layout: u32,
        pub pitch: u32,
        pub rows: u32,
        pub _pad: u32,
        pub written: u64,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layouts_are_pointer_width_independent() {
        assert_eq!(std::mem::size_of::<Call>(), 24);
        assert_eq!(std::mem::size_of::<Push>(), 40);
        assert_eq!(std::mem::size_of::<Format>(), 64);
        assert_eq!(std::mem::size_of::<Peek>(), 96);
        assert_eq!(std::mem::size_of::<Pop>(), 40);
        assert_eq!(std::mem::size_of::<CreateAac>(), 32);
        assert_eq!(std::mem::size_of::<CreateOpus>(), 32);
        assert_eq!(std::mem::size_of::<CreateVideo>(), 32);
        assert_eq!(std::mem::size_of::<VideoCaps>(), 16);
        assert_eq!(std::mem::size_of::<AacDecode>(), 40);
        assert_eq!(std::mem::size_of::<CreateEnc>(), 32);
        assert_eq!(std::mem::size_of::<EncPush>(), 48);
        assert_eq!(std::mem::size_of::<EncPeek>(), 40);
        assert_eq!(std::mem::size_of::<EncPop>(), 24);
        assert_eq!(std::mem::size_of::<PopSurface>(), 40);
        assert_eq!(std::mem::align_of::<Call>(), 8);
        // crates/vmmate-wic/src/com/hw.rs asserts the same
        assert_eq!(std::mem::size_of::<ImageCaps>(), 8);
        assert_eq!(std::mem::size_of::<ImageDecode>(), 64);
        assert_eq!(std::mem::size_of::<ImageInfo>(), 48);
        // engine/media/ffdec_abi.h's _Static_asserts
        assert_eq!(std::mem::size_of::<ffdec::Create>(), 56);
        assert_eq!(std::mem::size_of::<ffdec::Push>(), 40);
        assert_eq!(std::mem::size_of::<ffdec::Peek>(), 56);
        assert_eq!(std::mem::size_of::<ffdec::Pop>(), 40);
    }
}

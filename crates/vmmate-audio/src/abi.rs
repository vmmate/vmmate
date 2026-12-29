//! The unix-call interface between Wine's mmdevapi.dll (PE) and its audio driver's unix side
//! (winecoreaudio.so): call numbers and parameter blocks, 64-bit and WoW64 (32-bit pointers),
//! laid out as Wine's dlls/mmdevapi/unixlib.h compiles on a 64-bit host. Also the Windows
//! constants the stream engine answers with (audioclient.h, mmreg.h, ksmedia.h).

#![allow(
    dead_code,
    reason = "the whole interface is mirrored; some members are only forwarded"
)]

use std::ffi::c_void;

pub type Hresult = i32;
pub type StreamHandle = u64;
pub type Handle = *mut c_void;

pub const S_OK: Hresult = 0;
pub const S_FALSE: Hresult = 1;
pub const E_NOTIMPL: Hresult = 0x8000_4001_u32 as i32;
pub const E_POINTER: Hresult = 0x8000_4003_u32 as i32;
pub const E_FAIL: Hresult = 0x8000_4005_u32 as i32;
pub const E_OUTOFMEMORY: Hresult = 0x8007_000E_u32 as i32;
pub const E_INVALIDARG: Hresult = 0x8007_0057_u32 as i32;
/// HRESULT_FROM_WIN32(ERROR_INVALID_NAME): a second SetEventHandle
pub const HR_ERROR_INVALID_NAME: Hresult = 0x8007_007B_u32 as i32;

const fn audclnt_err(n: u32) -> Hresult {
    (0x8889_0000 | n) as i32
}
pub const AUDCLNT_E_NOT_INITIALIZED: Hresult = audclnt_err(1);
pub const AUDCLNT_E_DEVICE_INVALIDATED: Hresult = audclnt_err(4);
pub const AUDCLNT_E_NOT_STOPPED: Hresult = audclnt_err(5);
pub const AUDCLNT_E_BUFFER_TOO_LARGE: Hresult = audclnt_err(6);
pub const AUDCLNT_E_OUT_OF_ORDER: Hresult = audclnt_err(7);
pub const AUDCLNT_E_UNSUPPORTED_FORMAT: Hresult = audclnt_err(8);
pub const AUDCLNT_E_INVALID_SIZE: Hresult = audclnt_err(9);
pub const AUDCLNT_E_BUFFER_OPERATION_PENDING: Hresult = audclnt_err(0x0b);
pub const AUDCLNT_E_EVENTHANDLE_NOT_EXPECTED: Hresult = audclnt_err(0x11);
pub const AUDCLNT_E_EVENTHANDLE_NOT_SET: Hresult = audclnt_err(0x14);

pub const AUDCLNT_SHAREMODE_SHARED: u32 = 0;
pub const AUDCLNT_SHAREMODE_EXCLUSIVE: u32 = 1;
pub const AUDCLNT_STREAMFLAGS_EVENTCALLBACK: u32 = 0x0004_0000;
pub const AUDCLNT_STREAMFLAGS_RATEADJUST: u32 = 0x0010_0000;
pub const AUDCLNT_BUFFERFLAGS_SILENT: u32 = 0x2;

pub const E_RENDER: u32 = 0;
pub const E_CAPTURE: u32 = 1;

pub const STATUS_SUCCESS: u32 = 0;
pub const STATUS_NOT_IMPLEMENTED: u32 = 0xC000_0002;

pub const WAVE_FORMAT_PCM: u16 = 1;
pub const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;
pub const WAVE_FORMAT_ALAW: u16 = 6;
pub const WAVE_FORMAT_MULAW: u16 = 7;
pub const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;

/// KSDATAFORMAT_SUBTYPE_* share this tail: {0000xxxx-0000-0010-8000-00aa00389b71}, xxxx = tag.
pub const KSDATAFORMAT_TAIL: [u8; 12] = [
    0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xaa, 0x00, 0x38, 0x9b, 0x71,
];

/// WAVEFORMATEX (packed to 2 bytes in mmreg.h: 18 bytes)
#[repr(C, packed(2))]
#[derive(Clone, Copy, Default, Debug)]
pub struct WaveFormatEx {
    pub format_tag: u16,
    pub channels: u16,
    pub samples_per_sec: u32,
    pub avg_bytes_per_sec: u32,
    pub block_align: u16,
    pub bits_per_sample: u16,
    pub cb_size: u16,
}

/// WAVEFORMATEXTENSIBLE (40 bytes)
#[repr(C, packed(2))]
#[derive(Clone, Copy, Default, Debug)]
pub struct WaveFormatExtensible {
    pub format: WaveFormatEx,
    pub valid_bits_per_sample: u16,
    pub channel_mask: u32,
    pub sub_format: [u8; 16],
}

/// enum unix_funcs (dlls/mmdevapi/unixlib.h)
pub mod func {
    pub const PROCESS_ATTACH: usize = 0;
    pub const PROCESS_DETACH: usize = 1;
    pub const MAIN_LOOP: usize = 2;
    pub const GET_ENDPOINT_IDS: usize = 3;
    pub const CREATE_STREAM: usize = 4;
    pub const RELEASE_STREAM: usize = 5;
    pub const START: usize = 6;
    pub const STOP: usize = 7;
    pub const RESET: usize = 8;
    pub const TIMER_LOOP: usize = 9;
    pub const GET_RENDER_BUFFER: usize = 10;
    pub const RELEASE_RENDER_BUFFER: usize = 11;
    pub const GET_CAPTURE_BUFFER: usize = 12;
    pub const RELEASE_CAPTURE_BUFFER: usize = 13;
    pub const IS_FORMAT_SUPPORTED: usize = 14;
    pub const GET_LOOPBACK_CAPTURE_DEVICE: usize = 15;
    pub const GET_MIX_FORMAT: usize = 16;
    pub const GET_DEVICE_PERIOD: usize = 17;
    pub const GET_BUFFER_SIZE: usize = 18;
    pub const GET_LATENCY: usize = 19;
    pub const GET_CURRENT_PADDING: usize = 20;
    pub const GET_NEXT_PACKET_SIZE: usize = 21;
    pub const GET_FREQUENCY: usize = 22;
    pub const GET_POSITION: usize = 23;
    pub const SET_VOLUMES: usize = 24;
    pub const SET_EVENT_HANDLE: usize = 25;
    pub const SET_SAMPLE_RATE: usize = 26;
    pub const TEST_CONNECT: usize = 27;
    pub const IS_STARTED: usize = 28;
    pub const GET_PROP_VALUE: usize = 29;
    pub const MIDI_GET_DRIVER: usize = 30;
    pub const MIDI_INIT: usize = 31;
    pub const MIDI_RELEASE: usize = 32;
    pub const MIDI_OUT_MESSAGE: usize = 33;
    pub const MIDI_IN_MESSAGE: usize = 34;
    pub const MIDI_NOTIFY_WAIT: usize = 35;
    pub const AUX_MESSAGE: usize = 36;
    pub const COUNT: usize = 37;
}

// ---- 64-bit parameter blocks ----

#[repr(C)]
pub struct CreateStreamParams {
    pub name: *const u16,
    pub device: *const u8,
    pub flow: u32,
    pub share: u32,
    pub flags: u32,
    pub duration: i64,
    pub period: i64,
    pub fmt: *const WaveFormatEx,
    pub result: Hresult,
    pub channel_count: *mut u32,
    pub stream: *mut StreamHandle,
}

#[repr(C)]
pub struct ReleaseStreamParams {
    pub stream: StreamHandle,
    pub timer_thread: Handle,
    pub result: Hresult,
}

/// start, stop, reset, is_started (same layout on both widths)
#[repr(C)]
pub struct StreamResultParams {
    pub stream: StreamHandle,
    pub result: Hresult,
}

#[repr(C)]
pub struct TimerLoopParams {
    pub stream: StreamHandle,
}

#[repr(C)]
pub struct GetRenderBufferParams {
    pub stream: StreamHandle,
    pub frames: u32,
    pub result: Hresult,
    pub data: *mut *mut u8,
}

/// same layout on both widths
#[repr(C)]
pub struct ReleaseRenderBufferParams {
    pub stream: StreamHandle,
    pub written_frames: u32,
    pub flags: u32,
    pub result: Hresult,
}

#[repr(C)]
pub struct IsFormatSupportedParams {
    pub device: *const u8,
    pub flow: u32,
    pub share: u32,
    pub fmt_in: *const WaveFormatEx,
    pub result: Hresult,
}

#[repr(C)]
pub struct GetDevicePeriodParams {
    pub device: *const u8,
    pub flow: u32,
    pub result: Hresult,
    pub def_period: *mut i64,
    pub min_period: *mut i64,
}

/// get_buffer_size, get_current_padding, get_next_packet_size: a UINT32 out
#[repr(C)]
pub struct StreamU32OutParams {
    pub stream: StreamHandle,
    pub result: Hresult,
    pub out: *mut u32,
}

/// get_latency (REFERENCE_TIME out), get_frequency (UINT64 out)
#[repr(C)]
pub struct StreamU64OutParams {
    pub stream: StreamHandle,
    pub result: Hresult,
    pub out: *mut u64,
}

#[repr(C)]
pub struct GetPositionParams {
    pub stream: StreamHandle,
    pub device: i32,
    pub result: Hresult,
    pub pos: *mut u64,
    pub qpctime: *mut u64,
}

#[repr(C)]
pub struct SetVolumesParams {
    pub stream: StreamHandle,
    pub master_volume: f32,
    pub volumes: *const f32,
    pub session_volumes: *const f32,
}

#[repr(C)]
pub struct SetEventHandleParams {
    pub stream: StreamHandle,
    pub event: Handle,
    pub result: Hresult,
}

/// same layout on both widths
#[repr(C)]
pub struct SetSampleRateParams {
    pub stream: StreamHandle,
    pub rate: f32,
    pub result: Hresult,
}

// ---- WoW64 (32-bit caller) parameter blocks: pointers are 32-bit ----

pub type Ptr32 = u32;

#[repr(C)]
pub struct CreateStreamParams32 {
    pub name: Ptr32,
    pub device: Ptr32,
    pub flow: u32,
    pub share: u32,
    pub flags: u32,
    pub duration: i64,
    pub period: i64,
    pub fmt: Ptr32,
    pub result: Hresult,
    pub channel_count: Ptr32,
    pub stream: Ptr32,
}

#[repr(C)]
pub struct ReleaseStreamParams32 {
    pub stream: StreamHandle,
    pub timer_thread: Ptr32,
    pub result: Hresult,
}

#[repr(C)]
pub struct GetRenderBufferParams32 {
    pub stream: StreamHandle,
    pub frames: u32,
    pub result: Hresult,
    pub data: Ptr32,
}

#[repr(C)]
pub struct IsFormatSupportedParams32 {
    pub device: Ptr32,
    pub flow: u32,
    pub share: u32,
    pub fmt_in: Ptr32,
    pub result: Hresult,
}

#[repr(C)]
pub struct GetDevicePeriodParams32 {
    pub device: Ptr32,
    pub flow: u32,
    pub result: Hresult,
    pub def_period: Ptr32,
    pub min_period: Ptr32,
}

#[repr(C)]
pub struct StreamOutParams32 {
    pub stream: StreamHandle,
    pub result: Hresult,
    pub out: Ptr32,
}

#[repr(C)]
pub struct GetPositionParams32 {
    pub stream: StreamHandle,
    pub device: i32,
    pub result: Hresult,
    pub pos: Ptr32,
    pub qpctime: Ptr32,
}

#[repr(C)]
pub struct SetVolumesParams32 {
    pub stream: StreamHandle,
    pub master_volume: f32,
    pub volumes: Ptr32,
    pub session_volumes: Ptr32,
}

#[repr(C)]
pub struct SetEventHandleParams32 {
    pub stream: StreamHandle,
    pub event: Ptr32,
    pub result: Hresult,
}

/// kernelbase's MulDiv as Wine's drivers use it (round half away from zero, -1 on overflow)
pub fn muldiv(a: i64, b: i64, c: i64) -> i64 {
    if c == 0 {
        return -1;
    }
    let (a, c) = if c < 0 { (-a, -c) } else { (a, c) };
    let p = a as i128 * b as i128;
    let r = if p >= 0 {
        (p + (c as i128 / 2)) / c as i128
    } else {
        (p - (c as i128 / 2)) / c as i128
    };
    if r > i32::MAX as i128 || r < -(i32::MAX as i128) {
        -1
    } else {
        r as i64
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::{offset_of, size_of};

    #[test]
    fn layouts_match_wine_on_a_64_bit_host() {
        assert_eq!(size_of::<WaveFormatEx>(), 18);
        assert_eq!(size_of::<WaveFormatExtensible>(), 40);
        assert_eq!(offset_of!(CreateStreamParams, duration), 32);
        assert_eq!(offset_of!(CreateStreamParams, fmt), 48);
        assert_eq!(offset_of!(CreateStreamParams, stream), 72);
        assert_eq!(offset_of!(CreateStreamParams32, duration), 24);
        assert_eq!(offset_of!(CreateStreamParams32, fmt), 40);
        assert_eq!(size_of::<CreateStreamParams32>(), 56);
        assert_eq!(offset_of!(GetRenderBufferParams, data), 16);
        assert_eq!(offset_of!(GetRenderBufferParams32, data), 16);
        assert_eq!(offset_of!(GetPositionParams, pos), 16);
        assert_eq!(offset_of!(GetPositionParams32, qpctime), 20);
        assert_eq!(offset_of!(ReleaseStreamParams32, result), 12);
        assert_eq!(offset_of!(SetVolumesParams32, session_volumes), 16);
    }

    #[test]
    fn muldiv_rounds_like_kernelbase() {
        assert_eq!(muldiv(100_000, 48_000, 10_000_000), 480);
        assert_eq!(muldiv(5, 3, 2), 8);
        assert_eq!(muldiv(-5, 3, 2), -8);
        assert_eq!(muldiv(1, 1, 0), -1);
    }
}

//! AAC decoding on AudioToolbox (macOS): one raw AAC access unit in, interleaved PCM out
//! (32-bit float or 16-bit integer, the stream's channels or a stereo downmix). Written from
//! Apple's SDK headers (AudioToolbox/AudioConverter.h, CoreAudioTypes.h).

use crate::aac::AudioConfig;
use std::ffi::c_void;
use std::ptr::null_mut;

type OsStatus = i32;
type Converter = *mut c_void;

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct Asbd {
    sample_rate: f64,
    format_id: u32,
    format_flags: u32,
    bytes_per_packet: u32,
    frames_per_packet: u32,
    bytes_per_frame: u32,
    channels_per_frame: u32,
    bits_per_channel: u32,
    reserved: u32,
}

#[repr(C)]
struct AudioBuffer {
    channels: u32,
    size: u32,
    data: *mut c_void,
}

#[repr(C)]
struct AudioBufferList {
    count: u32,
    buffers: [AudioBuffer; 1],
}

#[repr(C)]
struct PacketDescription {
    start_offset: i64,
    variable_frames: u32,
    size: u32,
}

type InputProc = unsafe extern "C" fn(
    conv: Converter,
    packets: *mut u32,
    data: *mut AudioBufferList,
    descs: *mut *mut PacketDescription,
    user: *mut c_void,
) -> OsStatus;

#[link(name = "AudioToolbox", kind = "framework")]
unsafe extern "C" {
    fn AudioConverterNew(src: *const Asbd, dst: *const Asbd, out: *mut Converter) -> OsStatus;
    fn AudioConverterDispose(conv: Converter) -> OsStatus;
    fn AudioConverterReset(conv: Converter) -> OsStatus;
    fn AudioConverterSetProperty(
        conv: Converter,
        id: u32,
        size: u32,
        data: *const c_void,
    ) -> OsStatus;
    fn AudioConverterFillComplexBuffer(
        conv: Converter,
        proc_: InputProc,
        user: *mut c_void,
        packets: *mut u32,
        out: *mut AudioBufferList,
        descs: *mut PacketDescription,
    ) -> OsStatus;
}

const fn fourcc(s: &[u8; 4]) -> u32 {
    u32::from_be_bytes(*s)
}
const FORMAT_AAC: u32 = fourcc(b"aac ");
const FORMAT_AAC_HE: u32 = fourcc(b"aach");
const FORMAT_AAC_HE_V2: u32 = fourcc(b"aacp");
const FORMAT_LPCM: u32 = fourcc(b"lpcm");
/// kAudioFormatOpus.
const FORMAT_OPUS: u32 = fourcc(b"opus");
const FLAG_FLOAT: u32 = 1;
const FLAG_SIGNED: u32 = 4;
const FLAG_PACKED: u32 = 8;
const PROP_MAGIC_COOKIE: u32 = fourcc(b"dmgc");
/// Our input procedure's "no more input now" status (any non-zero code ends the fill).
const NO_MORE: OsStatus = 0x6e6d6f72; // 'nmor'

/// Output sample format.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sample {
    F32,
    I16,
}

impl Sample {
    pub fn bytes(self) -> u32 {
        match self {
            Sample::F32 => 4,
            Sample::I16 => 2,
        }
    }
}

/// The ES descriptor AudioToolbox takes as an AAC decoder's magic cookie (ISO/IEC 14496-1
/// §7.2.6.5: ES_Descriptor > DecoderConfigDescriptor > DecoderSpecificInfo = the
/// AudioSpecificConfig, then SLConfigDescriptor).
fn esds(asc: &[u8]) -> Vec<u8> {
    fn desc(tag: u8, body: &[u8], out: &mut Vec<u8>) {
        out.push(tag);
        // expandable size, 4 bytes (always valid)
        let n = body.len() as u32;
        out.extend_from_slice(&[
            0x80 | (n >> 21) as u8 & 0x7f,
            0x80 | (n >> 14) as u8 & 0x7f,
            0x80 | (n >> 7) as u8 & 0x7f,
            n as u8 & 0x7f,
        ]);
        out.extend_from_slice(body);
    }
    let mut dsi = Vec::new();
    desc(0x05, asc, &mut dsi);
    // objectTypeIndication 0x40 (MPEG-4 audio), streamType 5 (audio) << 2 | 1, bufferSize, bitrates
    let mut dcd_body = vec![0x40, 0x15, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    dcd_body.extend_from_slice(&dsi);
    let mut dcd = Vec::new();
    desc(0x04, &dcd_body, &mut dcd);
    let mut es_body = vec![0, 0, 0]; // ES_ID 0, flags 0
    es_body.extend_from_slice(&dcd);
    desc(0x06, &[0x02], &mut es_body);
    let mut out = Vec::new();
    desc(0x03, &es_body, &mut out);
    out
}

/// What the input procedure hands the converter: one packet, once. Lives in its decoder's
/// [`Input`] (boxed): the converter may keep the packet description and data pointers it was
/// given until it calls the input procedure again, which can be in a later decode call.
struct Feed {
    data: *const u8,
    len: u32,
    /// The packet's frames for a variable-duration format (Opus), else 0.
    frames: u32,
    desc: PacketDescription,
    given: bool,
}

unsafe extern "C" fn input_proc(
    _conv: Converter,
    packets: *mut u32,
    data: *mut AudioBufferList,
    descs: *mut *mut PacketDescription,
    user: *mut c_void,
) -> OsStatus {
    // SAFETY: AudioConverter passes the pointers it documents; `user` is our live Feed.
    unsafe {
        let f = &mut *(user as *mut Feed);
        if f.given || f.len == 0 {
            *packets = 0;
            return NO_MORE;
        }
        f.given = true;
        *packets = 1;
        (*data).count = 1;
        (*data).buffers[0] = AudioBuffer {
            channels: 0,
            size: f.len,
            data: f.data as *mut c_void,
        };
        f.desc = PacketDescription {
            start_offset: 0,
            variable_frames: f.frames,
            size: f.len,
        };
        if !descs.is_null() {
            *descs = &mut f.desc;
        }
        0
    }
}

/// A decoder's input side: the feed and the packet bytes the converter was handed. The packet
/// is copied: `held` is the one last given to the converter (kept unchanged until the input
/// procedure runs again), `next` the one being handed in now; they swap once the converter took
/// `next`.
struct Input {
    feed: Box<Feed>,
    held: Vec<u8>,
    next: Vec<u8>,
}

impl Input {
    fn new() -> Input {
        Input {
            feed: Box::new(Feed {
                data: std::ptr::null(),
                len: 0,
                frames: 0,
                desc: PacketDescription {
                    start_offset: 0,
                    variable_frames: 0,
                    size: 0,
                },
                given: true,
            }),
            held: Vec::new(),
            next: Vec::new(),
        }
    }
}

/// An AAC decoder session.
pub struct AtAac {
    conv: Converter,
    input: Input,
    pub channels: u32,
    pub sample_rate: u32,
    pub sample: Sample,
    /// Frames per output call (1024; 2048 for HE-AAC's doubled rate).
    pub frames: u32,
    /// The stream's own channels are output (not a downmix): reorder them to WAVE order.
    reorder: bool,
}

/// AAC channel order (ISO/IEC 14496-3 Table 1.19: C, L, R, Ls, Rs, LFE...) to the WAVE order
/// Windows' decoder outputs (FL, FR, FC, LFE, BL, BR): for each output channel, its AAC index.
fn wave_order(channels: u32) -> Option<&'static [usize]> {
    match channels {
        3 => Some(&[1, 2, 0]),
        4 => Some(&[1, 2, 0, 3]),
        5 => Some(&[1, 2, 0, 3, 4]),
        6 => Some(&[1, 2, 0, 5, 3, 4]),
        _ => None,
    }
}

fn reorder(data: &mut [u8], frame_bytes: usize, sample_bytes: usize, map: &[usize]) {
    let mut tmp = [0u8; 32];
    for frame in data.chunks_exact_mut(frame_bytes) {
        tmp[..frame_bytes].copy_from_slice(frame);
        for (dst, &src) in map.iter().enumerate() {
            frame[dst * sample_bytes..(dst + 1) * sample_bytes]
                .copy_from_slice(&tmp[src * sample_bytes..(src + 1) * sample_bytes]);
        }
    }
}

// SAFETY: the converter is used from one thread at a time (&mut self).
unsafe impl Send for AtAac {}

impl AtAac {
    /// A decoder for `config`, producing `channels` (the stream's or 2 for a downmix) at the
    /// stream's rate in `sample` format.
    pub fn new(config: &AudioConfig, channels: u32, sample: Sample) -> Result<AtAac, OsStatus> {
        let in_channels = config.channels().unwrap_or(channels);
        let format_id = match config.object_type {
            5 => FORMAT_AAC_HE,
            29 => FORMAT_AAC_HE_V2,
            _ => FORMAT_AAC,
        };
        let src = Asbd {
            sample_rate: config.sample_rate as f64,
            format_id,
            frames_per_packet: 1024,
            channels_per_frame: in_channels,
            ..Default::default()
        };
        let conv = converter(&src, channels, sample, Some(&esds(&config.raw)))?;
        let reorder = config.channels() == Some(channels);
        Ok(AtAac {
            conv,
            channels,
            sample_rate: config.sample_rate,
            sample,
            frames: 1024,
            reorder,
            input: Input::new(),
        })
    }

    /// Decodes one raw access unit into `out` (interleaved); returns the bytes written.
    pub fn decode(&mut self, packet: &[u8], out: &mut [u8]) -> Result<usize, OsStatus> {
        let frame_bytes = (self.sample.bytes() * self.channels) as usize;
        let written = fill(
            self.conv,
            &mut self.input,
            self.channels,
            frame_bytes,
            packet,
            0,
            out,
        )?;
        if let Some(map) = wave_order(self.channels).filter(|_| self.reorder) {
            reorder(
                &mut out[..written],
                frame_bytes,
                self.sample.bytes() as usize,
                map,
            );
        }
        Ok(written)
    }

    /// Forgets decoder state (flush, seek).
    pub fn reset(&mut self) {
        // SAFETY: live converter.
        unsafe { AudioConverterReset(self.conv) };
    }
}

/// Decodes one packet (`frames` its duration for a variable-duration format, else 0) through
/// `conv` into `out` (interleaved, `frame_bytes` per frame); returns the bytes written. Fills
/// until the converter has consumed the packet and returns nothing more.
fn fill(
    conv: Converter,
    input: &mut Input,
    channels: u32,
    frame_bytes: usize,
    packet: &[u8],
    frames_in: u32,
    out: &mut [u8],
) -> Result<usize, OsStatus> {
    let Ok(len) = u32::try_from(packet.len()) else {
        return Err(-50); // paramErr
    };
    // `held` may still be read by the converter: the packet goes into `next`
    input.next.clear();
    input.next.extend_from_slice(packet);
    let feed = &mut *input.feed;
    feed.data = input.next.as_ptr();
    feed.len = len;
    feed.frames = frames_in;
    feed.given = false;
    let r = fill_loop(conv, feed, channels, frame_bytes, out);
    if input.feed.given {
        // the converter took `next` (and let go of `held` when it asked again)
        std::mem::swap(&mut input.held, &mut input.next);
    }
    r
}

fn fill_loop(
    conv: Converter,
    feed: &mut Feed,
    channels: u32,
    frame_bytes: usize,
    out: &mut [u8],
) -> Result<usize, OsStatus> {
    let mut written = 0usize;
    loop {
        let room = out.len() - written;
        let mut frames = (room / frame_bytes) as u32;
        if frames == 0 {
            break;
        }
        let Some(size) = frames.checked_mul(frame_bytes as u32) else {
            return Err(-50);
        };
        let mut list = AudioBufferList {
            count: 1,
            buffers: [AudioBuffer {
                channels,
                size,
                data: out[written..].as_mut_ptr() as *mut c_void,
            }],
        };
        // SAFETY: the buffer list describes the rest of `out`; feed outlives the call.
        let st = unsafe {
            AudioConverterFillComplexBuffer(
                conv,
                input_proc,
                feed as *mut Feed as *mut c_void,
                &mut frames,
                &mut list,
                null_mut(),
            )
        };
        // the converter reports at most the frames it was given room for
        written += (frames as usize).min((out.len() - written) / frame_bytes) * frame_bytes;
        if st != 0 && st != NO_MORE {
            return Err(st);
        }
        if frames == 0 || st == NO_MORE {
            break;
        }
    }
    Ok(written)
}

/// A new AudioToolbox converter from `src` to interleaved packed `channels` x `sample` PCM at
/// the same rate, with an optional magic cookie.
fn converter(
    src: &Asbd,
    channels: u32,
    sample: Sample,
    cookie: Option<&[u8]>,
) -> Result<Converter, OsStatus> {
    let b = sample.bytes();
    let dst = Asbd {
        sample_rate: src.sample_rate,
        format_id: FORMAT_LPCM,
        format_flags: FLAG_PACKED
            | if sample == Sample::F32 {
                FLAG_FLOAT
            } else {
                FLAG_SIGNED
            },
        bytes_per_packet: b * channels,
        frames_per_packet: 1,
        bytes_per_frame: b * channels,
        channels_per_frame: channels,
        bits_per_channel: b * 8,
        reserved: 0,
    };
    let mut conv: Converter = null_mut();
    // SAFETY: valid descriptions; the cookie buffer lives across the call.
    unsafe {
        let st = AudioConverterNew(src, &dst, &mut conv);
        if st != 0 || conv.is_null() {
            return Err(st);
        }
        if let Some(cookie) = cookie {
            let st = AudioConverterSetProperty(
                conv,
                PROP_MAGIC_COOKIE,
                cookie.len() as u32,
                cookie.as_ptr() as *const c_void,
            );
            if st != 0 {
                AudioConverterDispose(conv);
                return Err(st);
            }
        }
    }
    Ok(conv)
}

/// An Opus decoder session (mono or stereo, 48 kHz). AudioToolbox's Opus decoder needs no magic
/// cookie (the OpusHead is parsed here, crate::opus); its converter is made for variable-duration
/// packets and each packet's duration comes from its TOC byte. It outputs 120 samples fewer for
/// the first packet after creation (not after a reset). The OpusHead's pre-skip is not applied
/// (a few ms at the start of a stream, not trimmed).
pub struct AtOpus {
    conv: Converter,
    pub channels: u32,
    pub sample: Sample,
    /// Output gain from the OpusHead (linear, at most ±[`MAX_GAIN_DB`]), applied to float and
    /// (saturating) 16-bit output; 1.0 for none.
    gain: f32,
    input: Input,
}

/// The largest OpusHead output gain applied, in dB either way: a header's gain is the stream's
/// own (RFC 7845 §5.1 allows ±128 dB); a larger one only makes noise or silence.
const MAX_GAIN_DB: f32 = 18.0;

/// The linear gain for an OpusHead gain (Q7.8 dB), clamped to ±[`MAX_GAIN_DB`].
fn head_gain(q78: i16) -> f32 {
    let db = (q78 as f32 / 256.0).clamp(-MAX_GAIN_DB, MAX_GAIN_DB);
    10f32.powf(db / 20.0)
}

/// Scales interleaved samples by `gain`: floats as they are, 16-bit samples rounded and
/// saturated.
fn apply_gain(data: &mut [u8], sample: Sample, gain: f32) {
    if gain == 1.0 {
        return;
    }
    match sample {
        Sample::F32 => {
            for c in data.as_chunks_mut::<4>().0 {
                *c = (f32::from_le_bytes(*c) * gain).to_le_bytes();
            }
        }
        _ => {
            for c in data.as_chunks_mut::<2>().0 {
                let v = (i16::from_le_bytes(*c) as f32 * gain).round();
                *c = (v.clamp(i16::MIN as f32, i16::MAX as f32) as i16).to_le_bytes();
            }
        }
    }
}

// SAFETY: the converter is used from one thread at a time (&mut self).
unsafe impl Send for AtOpus {}

impl AtOpus {
    /// A decoder for the stream `head` describes, producing `channels` (1 or 2: the stream's, or a
    /// mono/stereo conversion) in `sample` format.
    pub fn new(
        head: &crate::opus::Head,
        channels: u32,
        sample: Sample,
    ) -> Result<AtOpus, OsStatus> {
        if !(1..=2).contains(&channels) {
            return Err(-50);
        }
        let src = Asbd {
            sample_rate: crate::opus::RATE as f64,
            format_id: FORMAT_OPUS,
            frames_per_packet: 0,
            channels_per_frame: head.channels as u32,
            ..Default::default()
        };
        let conv = converter(&src, channels, sample, None)?;
        // RFC 7845 §5.1: gain in Q7.8 dB, applied as 10^(g/(20*256))
        let gain = head_gain(head.gain);
        Ok(AtOpus {
            conv,
            channels,
            sample,
            gain,
            input: Input::new(),
        })
    }

    /// The bytes one packet can decode to at most (120 ms).
    pub fn max_output(&self) -> usize {
        (crate::opus::MAX_PACKET_FRAMES * self.channels * self.sample.bytes()) as usize
    }

    /// Decodes one Opus packet into `out` (interleaved); returns the bytes written. A packet
    /// whose TOC is malformed, or an `out` shorter than the packet's duration, is refused before
    /// the decoder sees it.
    pub fn decode(&mut self, packet: &[u8], out: &mut [u8]) -> Result<usize, OsStatus> {
        let frames = crate::opus::packet_samples(packet).ok_or(-50)?;
        let frame_bytes = (self.sample.bytes() * self.channels) as usize;
        if out.len() < frames as usize * frame_bytes {
            return Err(-50);
        }
        // room for exactly this packet: the converter never writes past its duration
        let room = &mut out[..frames as usize * frame_bytes];
        let written = fill(
            self.conv,
            &mut self.input,
            self.channels,
            frame_bytes,
            packet,
            frames,
            room,
        )?;
        apply_gain(&mut out[..written], self.sample, self.gain);
        Ok(written)
    }

    /// Forgets decoder state (flush, seek).
    pub fn reset(&mut self) {
        // SAFETY: live converter.
        unsafe { AudioConverterReset(self.conv) };
    }
}

impl Drop for AtOpus {
    fn drop(&mut self) {
        // SAFETY: we own the converter.
        unsafe { AudioConverterDispose(self.conv) };
    }
}

impl Drop for AtAac {
    fn drop(&mut self) {
        // SAFETY: we own the converter.
        unsafe { AudioConverterDispose(self.conv) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aac_to_wave_order() {
        // one 6-channel frame of 16-bit samples C L R Ls Rs LFE = 1..6
        let mut d: Vec<u8> = [1u16, 2, 3, 4, 5, 6]
            .iter()
            .flat_map(|v| v.to_le_bytes())
            .collect();
        reorder(&mut d, 12, 2, wave_order(6).unwrap());
        let got: Vec<u16> = d
            .chunks(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        assert_eq!(got, vec![2, 3, 1, 6, 4, 5]); // L R C LFE Ls Rs
    }

    #[test]
    fn esds_layout() {
        let e = esds(&[0x12, 0x08]);
        assert_eq!(e[0], 0x03);
        let i = e.windows(2).position(|w| w == [0x12, 0x08]).unwrap();
        assert_eq!(e[i - 5], 0x05);
        assert_eq!(*e.last().unwrap(), 0x02);
    }

    #[test]
    fn opus_gain_is_clamped_and_saturates_int16() {
        assert_eq!(head_gain(0), 1.0);
        // +6 dB (Q7.8 1536) is about 2x; ±128 dB is held at ±18 dB
        assert!((head_gain(1536) - 1.995).abs() < 0.01);
        let max = 10f32.powf(18.0 / 20.0);
        assert!((head_gain(i16::MAX) - max).abs() < 1e-3);
        assert!((head_gain(i16::MIN) - 1.0 / max).abs() < 1e-4);
        let mut d: Vec<u8> = [20000i16, -20000, 100, -1]
            .iter()
            .flat_map(|v| v.to_le_bytes())
            .collect();
        apply_gain(&mut d, Sample::I16, 2.0);
        let got: Vec<i16> = d
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| i16::from_le_bytes(*c))
            .collect();
        assert_eq!(got, vec![i16::MAX, i16::MIN, 200, -2]);
        let mut f = 0.25f32.to_le_bytes().to_vec();
        apply_gain(&mut f, Sample::F32, 2.0);
        assert_eq!(f32::from_le_bytes(f[..4].try_into().unwrap()), 0.5);
    }

    /// The converter is handed a copy of the packet that stays put until it asks for input
    /// again: the caller's buffer may be reused at once, and the description's address is the
    /// decoder's own.
    #[test]
    fn packet_copy_outlives_the_call() {
        let c = AudioConfig::make(2, 44100, 2).unwrap();
        let mut d = AtAac::new(&c, 2, Sample::I16).expect("AudioToolbox AAC decoder");
        let mut out = vec![0u8; 0xc000];
        let mut pkt = vec![0x21u8; 10];
        let desc = &d.input.feed.desc as *const PacketDescription;
        let _ = d.decode(&pkt, &mut out);
        assert!(d.input.feed.given);
        assert_eq!(d.input.held, pkt);
        assert_eq!(d.input.feed.data, d.input.held.as_ptr());
        pkt.fill(0);
        assert_eq!(d.input.held, vec![0x21u8; 10]);
        let held = d.input.held.as_ptr();
        let _ = d.decode(&[0x22u8; 12], &mut out);
        // the second packet went into the other buffer; the first was kept until then
        assert_eq!(d.input.held, vec![0x22u8; 12]);
        assert_ne!(d.input.held.as_ptr(), held);
        assert_eq!(&d.input.feed.desc as *const PacketDescription, desc);
    }

    #[test]
    fn decoder_opens() {
        let c = AudioConfig::make(2, 44100, 2).unwrap();
        let mut d = AtAac::new(&c, 2, Sample::I16).expect("AudioToolbox AAC decoder");
        let mut out = vec![0u8; 0xc000];
        // garbage must fail cleanly, not crash
        let _ = d.decode(&[0u8; 10], &mut out);
    }
}

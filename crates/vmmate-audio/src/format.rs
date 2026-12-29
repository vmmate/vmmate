// SPDX-License-Identifier: LGPL-2.1-or-later (licenses/COPYING.LGPLv2.1)
// Derived from Wine's dlls/winecoreaudio.drv/coreaudio.c (LGPL-2.1-or-later; copyright the Wine
// authors named in that file's header): `default_mask` is that driver's get_channel_mask table,
// and the formats accepted follow its format checks, so mmdevapi sees the same results. The
// decoders, the channel matrix and the rest of this file are vmmate's.
//
//! Stream formats (WAVEFORMATEX / WAVEFORMATEXTENSIBLE) and their decoding to 32-bit float.
//!
//! What a shared-mode stream may use is what Wine's CoreAudio driver lets an AudioUnit take:
//! linear PCM (unsigned 8-bit, signed 16/24/32-bit), IEEE float (32/64-bit), mu-law and A-law, any
//! channel count, any rate. mmdevapi.dll validates the structure itself (block alignment, average
//! bytes, cbSize) before the driver sees it.

use crate::abi::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sample {
    U8,
    I16,
    I24,
    I32,
    F32,
    F64,
    MuLaw,
    ALaw,
}

impl Sample {
    pub fn bytes(self) -> usize {
        match self {
            Sample::U8 | Sample::MuLaw | Sample::ALaw => 1,
            Sample::I16 => 2,
            Sample::I24 => 3,
            Sample::I32 | Sample::F32 => 4,
            Sample::F64 => 8,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Format {
    pub sample: Sample,
    pub channels: u32,
    pub rate: u32,
    pub block_align: u32,
    /// speaker positions (dwChannelMask); 0 when unknown
    pub mask: u32,
}

pub const MAX_CHANNELS: u32 = 32;
pub const MAX_RATE: u32 = 768_000;

/// Reads a format the way the driver's AudioUnit description does. Err is the HRESULT
/// (AUDCLNT_E_UNSUPPORTED_FORMAT).
///
/// # Safety
/// `fmt` points to a readable WAVEFORMATEX, followed by the extensible part when its tag says so.
pub unsafe fn parse(fmt: *const WaveFormatEx) -> Result<Format, Hresult> {
    if fmt.is_null() {
        return Err(E_POINTER);
    }
    // SAFETY: the caller's contract; packed struct read unaligned
    let wf = unsafe { std::ptr::read_unaligned(fmt) };
    let (tag, mask) = if wf.format_tag == WAVE_FORMAT_EXTENSIBLE {
        // SAFETY: an extensible tag means the caller's buffer holds WAVEFORMATEXTENSIBLE
        let ext = unsafe { std::ptr::read_unaligned(fmt as *const WaveFormatExtensible) };
        if ext.sub_format[4..] != KSDATAFORMAT_TAIL || ext.sub_format[2..4] != [0, 0] {
            return Err(AUDCLNT_E_UNSUPPORTED_FORMAT);
        }
        let mask = ext.channel_mask;
        (
            u16::from_le_bytes([ext.sub_format[0], ext.sub_format[1]]),
            mask,
        )
    } else {
        (wf.format_tag, 0)
    };
    let bits = wf.bits_per_sample;
    let sample = match (tag, bits) {
        (WAVE_FORMAT_PCM, 8) => Sample::U8,
        (WAVE_FORMAT_PCM, 16) => Sample::I16,
        (WAVE_FORMAT_PCM, 24) => Sample::I24,
        (WAVE_FORMAT_PCM, 32) => Sample::I32,
        (WAVE_FORMAT_IEEE_FLOAT, 32) => Sample::F32,
        (WAVE_FORMAT_IEEE_FLOAT, 64) => Sample::F64,
        (WAVE_FORMAT_MULAW, 8) => Sample::MuLaw,
        (WAVE_FORMAT_ALAW, 8) => Sample::ALaw,
        _ => return Err(AUDCLNT_E_UNSUPPORTED_FORMAT),
    };
    let channels = wf.channels as u32;
    let rate = wf.samples_per_sec;
    let block_align = wf.block_align as u32;
    if channels == 0
        || channels > MAX_CHANNELS
        || rate == 0
        || rate > MAX_RATE
        || block_align != channels * sample.bytes() as u32
    {
        return Err(AUDCLNT_E_UNSUPPORTED_FORMAT);
    }
    Ok(Format {
        sample,
        channels,
        rate,
        block_align,
        mask,
    })
}

/// The silence byte pattern (unsigned 8-bit PCM rests at 128; mu-law/A-law at 0xff/0xd5).
pub fn silence_byte(s: Sample) -> u8 {
    match s {
        Sample::U8 => 0x80,
        Sample::MuLaw => 0xff,
        Sample::ALaw => 0xd5,
        _ => 0,
    }
}

fn mulaw(b: u8) -> f32 {
    let u = !b;
    let t = ((((u & 0x0f) as i32) << 3) + 0x84) << ((u & 0x70) >> 4);
    let v = if u & 0x80 != 0 { 0x84 - t } else { t - 0x84 };
    v as f32 / 32768.0
}

fn alaw(b: u8) -> f32 {
    let a = b ^ 0x55;
    let mut t = ((a & 0x0f) as i32) << 4;
    let seg = (a & 0x70) >> 4;
    match seg {
        0 => t += 8,
        1 => t += 0x108,
        _ => {
            t += 0x108;
            t <<= seg - 1;
        }
    }
    let v = if a & 0x80 != 0 { t } else { -t };
    v as f32 / 32768.0
}

/// Decodes `samples` interleaved samples from `src` into `dst` (f32 in [-1, 1)). The loops are
/// written for the auto-vectoriser (NEON on arm64): widen, convert, scale.
pub fn decode(sample: Sample, src: &[u8], dst: &mut [f32]) {
    let n = dst.len();
    match sample {
        Sample::F32 => {
            for (d, c) in dst.iter_mut().zip(src[..n * 4].as_chunks::<4>().0) {
                *d = f32::from_le_bytes([c[0], c[1], c[2], c[3]]);
            }
        }
        Sample::I16 => {
            const K: f32 = 1.0 / 32768.0;
            for (d, c) in dst.iter_mut().zip(src[..n * 2].as_chunks::<2>().0) {
                *d = i16::from_le_bytes([c[0], c[1]]) as f32 * K;
            }
        }
        Sample::U8 => {
            const K: f32 = 1.0 / 128.0;
            for (d, &b) in dst.iter_mut().zip(&src[..n]) {
                *d = (b as i32 - 128) as f32 * K;
            }
        }
        Sample::I24 => {
            const K: f32 = 1.0 / 8_388_608.0;
            for (d, c) in dst.iter_mut().zip(src[..n * 3].as_chunks::<3>().0) {
                let v = i32::from_le_bytes([0, c[0], c[1], c[2]]) >> 8;
                *d = v as f32 * K;
            }
        }
        Sample::I32 => {
            const K: f32 = 1.0 / 2_147_483_648.0;
            for (d, c) in dst.iter_mut().zip(src[..n * 4].as_chunks::<4>().0) {
                *d = i32::from_le_bytes([c[0], c[1], c[2], c[3]]) as f32 * K;
            }
        }
        Sample::F64 => {
            for (d, c) in dst.iter_mut().zip(src[..n * 8].as_chunks::<8>().0) {
                *d = f64::from_le_bytes([c[0], c[1], c[2], c[3], c[4], c[5], c[6], c[7]]) as f32;
            }
        }
        Sample::MuLaw => {
            for (d, &b) in dst.iter_mut().zip(&src[..n]) {
                *d = mulaw(b);
            }
        }
        Sample::ALaw => {
            for (d, &b) in dst.iter_mut().zip(&src[..n]) {
                *d = alaw(b);
            }
        }
    }
}

// speaker bits (ksmedia.h)
const FL: u32 = 0x1;
const FR: u32 = 0x2;
const FC: u32 = 0x4;
const LFE: u32 = 0x8;
const BL: u32 = 0x10;
const BR: u32 = 0x20;
const FLC: u32 = 0x40;
const FRC: u32 = 0x80;
const BC: u32 = 0x100;
const SL: u32 = 0x200;
const SR: u32 = 0x400;

/// Wine's default speaker mask for a channel count (winecoreaudio get_channel_mask)
pub fn default_mask(channels: u32) -> u32 {
    match channels {
        1 => FC,
        2 => FL | FR,
        3 => FL | FR | LFE,
        4 => FL | FR | BL | BR,
        5 => FL | FR | BL | BR | LFE,
        6 => FL | FR | FC | LFE | BL | BR,
        7 => FL | FR | FC | LFE | BL | BR | BC,
        8 => FL | FR | FC | LFE | BL | BR | SL | SR,
        _ => 0,
    }
}

/// The speaker of each channel of a stream: the set bits of the mask in order; channels beyond
/// the mask are unassigned (0).
fn speakers(channels: u32, mask: u32) -> Vec<u32> {
    let mask = if mask == 0 {
        default_mask(channels)
    } else {
        mask
    };
    let mut out = Vec::with_capacity(channels as usize);
    let mut m = mask;
    for _ in 0..channels {
        if m == 0 {
            out.push(0);
        } else {
            let bit = m & m.wrapping_neg();
            out.push(bit);
            m &= !bit;
        }
    }
    out
}

/// A channel matrix from a stream's channels to the device's: `m[s * dst + d]`. Same layouts
/// map one to one; a mono stream goes to both front speakers; surround folds into stereo
/// (centre and the rear/side pairs at -3 dB, LFE dropped) the way Windows' engine down-mixes.
pub fn channel_matrix(src_ch: u32, src_mask: u32, dst_ch: u32, dst_mask: u32) -> Vec<f32> {
    let (s, d) = (src_ch as usize, dst_ch as usize);
    let mut m = vec![0.0f32; s * d];
    let ss = speakers(src_ch, src_mask);
    let ds = speakers(dst_ch, dst_mask);
    let find = |bit: u32| ds.iter().position(|&x| x == bit && x != 0);
    const H: f32 = std::f32::consts::FRAC_1_SQRT_2;
    let (dfl, dfr) = (find(FL), find(FR));
    for (i, &sp) in ss.iter().enumerate() {
        if let Some(j) = find(sp) {
            m[i * d + j] = 1.0;
            continue;
        }
        // folds into the front pair when the device has one
        let (l, r) = match sp {
            FC if s == 1 => (1.0, 1.0),
            FC | BC => (H, H),
            BL | SL | FLC => (H, 0.0),
            BR | SR | FRC => (0.0, H),
            FL => (1.0, 0.0),
            FR => (0.0, 1.0),
            LFE => (0.0, 0.0),
            _ => {
                // unknown position: same index if the device has it
                if i < d {
                    m[i * d + i] = 1.0;
                }
                continue;
            }
        };
        match (dfl, dfr) {
            (Some(a), Some(b)) => {
                m[i * d + a] += l;
                m[i * d + b] += r;
            }
            _ => {
                // a mono device (or no front pair): everything to channel 0
                if d > 0 && sp != LFE {
                    m[i * d] += if s == 1 { 1.0 } else { H };
                }
            }
        }
    }
    m
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wfx(tag: u16, ch: u16, rate: u32, bits: u16) -> WaveFormatEx {
        let ba = ch * bits / 8;
        WaveFormatEx {
            format_tag: tag,
            channels: ch,
            samples_per_sec: rate,
            avg_bytes_per_sec: rate * ba as u32,
            block_align: ba,
            bits_per_sample: bits,
            cb_size: 0,
        }
    }

    #[test]
    fn parses_what_the_driver_takes() {
        let f = wfx(WAVE_FORMAT_PCM, 2, 44100, 16);
        // SAFETY: a valid local WAVEFORMATEX
        let p = unsafe { parse(&f) }.unwrap();
        assert_eq!(
            (p.sample, p.channels, p.rate, p.block_align),
            (Sample::I16, 2, 44100, 4)
        );
        let f = wfx(WAVE_FORMAT_PCM, 2, 44100, 12);
        // SAFETY: as above
        assert_eq!(unsafe { parse(&f) }, Err(AUDCLNT_E_UNSUPPORTED_FORMAT));
        let mut x = WaveFormatExtensible {
            format: wfx(WAVE_FORMAT_EXTENSIBLE, 6, 48000, 32),
            valid_bits_per_sample: 32,
            channel_mask: 0x3f,
            sub_format: [
                3, 0, 0, 0, 0, 0, 0x10, 0, 0x80, 0, 0, 0xaa, 0, 0x38, 0x9b, 0x71,
            ],
        };
        x.format.cb_size = 22;
        // SAFETY: a valid local WAVEFORMATEXTENSIBLE
        let p = unsafe { parse(&x.format) }.unwrap();
        assert_eq!((p.sample, p.channels, p.mask), (Sample::F32, 6, 0x3f));
    }

    #[test]
    fn decodes_every_sample_type() {
        let mut d = [0f32; 2];
        decode(Sample::I16, &[0x00, 0x80, 0xff, 0x7f], &mut d);
        assert_eq!(d[0], -1.0);
        assert!((d[1] - 0.99997).abs() < 1e-4);
        decode(Sample::U8, &[0, 128], &mut d);
        assert_eq!(d, [-1.0, 0.0]);
        decode(Sample::I24, &[0, 0, 0x80, 0xff, 0xff, 0xff], &mut d);
        assert_eq!(d[0], -1.0);
        assert!(d[1] < 0.0 && d[1] > -1e-6);
        decode(Sample::MuLaw, &[0xff, 0x00], &mut d);
        assert_eq!(d[0], 0.0);
        assert!(d[1] < -0.97);
        decode(Sample::ALaw, &[0xd5, 0x55], &mut d);
        assert!(d[0].abs() < 1e-3 && d[1].abs() < 1e-3);
    }

    #[test]
    fn matrices() {
        assert_eq!(channel_matrix(2, 0, 2, 0), vec![1.0, 0.0, 0.0, 1.0]);
        assert_eq!(channel_matrix(1, 0, 2, 0), vec![1.0, 1.0]);
        let m = channel_matrix(6, 0x3f, 2, 0x3);
        // FL FR FC LFE BL BR -> L R
        assert_eq!(&m[0..2], &[1.0, 0.0]);
        assert_eq!(&m[6..8], &[0.0, 0.0]);
        assert!((m[4] - std::f32::consts::FRAC_1_SQRT_2).abs() < 1e-6);
    }
}

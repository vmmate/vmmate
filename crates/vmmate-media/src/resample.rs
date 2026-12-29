//! Audio format conversion for the resampler class (`CLSID_CResamplerMediaObject`): sample
//! format (8/16/24/32-bit PCM, 32/64-bit float), channel mixing and sample-rate conversion.
//! Platform-independent and host-tested.
//!
//! Sample-rate conversion is a band-limited windowed-sinc interpolator (Kaiser window, 24 zero
//! crossings each side, 512 table phases with linear interpolation between them; cutoff at 0.94 of
//! the lower Nyquist frequency). Stop-band rejection is about 95 dB; the pass band is flat to
//! 0.1 dB up to about 0.9 of the lower Nyquist frequency.
//!
//! Timing: the filter is centred (zero phase): output frame `n` is the input signal at time
//! `n / out_rate`, so the output is not delayed relative to the input. The cost is look-ahead: an
//! output frame needs the input up to `half_width` frames after its position (24 frames when
//! upsampling, 24 * in/out when downsampling), so that many input frames stay buffered until
//! more input arrives or the stream is drained (`drain`), which ends the stream with silence
//! past its end. The total output of a drained stream is `ceil(in_frames * out_rate / in_rate)`
//! frames. Equal rates bypass the filter (format and channel conversion only, no latency).

use std::f64::consts::PI;

/// Bounds of what a stream may declare (Windows' resampler takes common rates; these keep
/// arithmetic and buffers bounded for anything a caller sends).
pub const MIN_RATE: u32 = 1000;
pub const MAX_RATE: u32 = 768_000;
pub const MAX_CHANNELS: u32 = 32;

/// Zero crossings of the sinc on each side of the centre.
const ZERO_CROSSINGS: usize = 24;
/// Table phases per input sample.
const PHASES: usize = 512;
const KAISER_BETA: f64 = 9.0;
const CUTOFF: f64 = 0.94;

/// How samples are stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SampleFormat {
    U8,
    I16,
    I24,
    I32,
    F32,
    F64,
}

impl SampleFormat {
    /// From a WAVE format's float flag and bits per sample.
    pub fn from_bits(float: bool, bits: u32) -> Option<SampleFormat> {
        Some(match (float, bits) {
            (false, 8) => SampleFormat::U8,
            (false, 16) => SampleFormat::I16,
            (false, 24) => SampleFormat::I24,
            (false, 32) => SampleFormat::I32,
            (true, 32) => SampleFormat::F32,
            (true, 64) => SampleFormat::F64,
            _ => return None,
        })
    }

    pub fn bytes(self) -> usize {
        match self {
            SampleFormat::U8 => 1,
            SampleFormat::I16 => 2,
            SampleFormat::I24 => 3,
            SampleFormat::I32 | SampleFormat::F32 => 4,
            SampleFormat::F64 => 8,
        }
    }

    pub fn is_float(self) -> bool {
        matches!(self, SampleFormat::F32 | SampleFormat::F64)
    }

    fn read(self, b: &[u8]) -> f32 {
        match self {
            SampleFormat::U8 => (b[0] as f32 - 128.0) / 128.0,
            SampleFormat::I16 => i16::from_le_bytes([b[0], b[1]]) as f32 / 32768.0,
            SampleFormat::I24 => {
                (i32::from_le_bytes([0, b[0], b[1], b[2]]) >> 8) as f32 / 8_388_608.0
            }
            SampleFormat::I32 => {
                (i32::from_le_bytes([b[0], b[1], b[2], b[3]]) as f64 / 2_147_483_648.0) as f32
            }
            SampleFormat::F32 => f32::from_le_bytes([b[0], b[1], b[2], b[3]]),
            SampleFormat::F64 => f64::from_le_bytes(b[..8].try_into().unwrap()) as f32,
        }
    }

    fn write(self, v: f32, b: &mut [u8]) {
        // Integer outputs round to nearest and saturate; NaN becomes 0.
        let v = if v.is_nan() { 0.0 } else { v };
        match self {
            SampleFormat::U8 => {
                b[0] = ((v * 128.0).round().clamp(-128.0, 127.0) as i32 + 128) as u8
            }
            SampleFormat::I16 => b[..2].copy_from_slice(
                &((v * 32768.0).round().clamp(-32768.0, 32767.0) as i16).to_le_bytes(),
            ),
            SampleFormat::I24 => {
                let x = (v as f64 * 8_388_608.0)
                    .round()
                    .clamp(-8_388_608.0, 8_388_607.0) as i32;
                b[..3].copy_from_slice(&x.to_le_bytes()[..3]);
            }
            SampleFormat::I32 => {
                let x = (v as f64 * 2_147_483_648.0)
                    .round()
                    .clamp(-2_147_483_648.0, 2_147_483_647.0) as i32;
                b[..4].copy_from_slice(&x.to_le_bytes());
            }
            SampleFormat::F32 => b[..4].copy_from_slice(&v.to_le_bytes()),
            SampleFormat::F64 => b[..8].copy_from_slice(&(v as f64).to_le_bytes()),
        }
    }
}

/// One side of the conversion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Shape {
    pub format: SampleFormat,
    pub channels: u32,
    pub rate: u32,
    /// WAVE channel mask (speaker positions); 0: the default for the channel count.
    pub mask: u32,
}

impl Shape {
    pub fn valid(&self) -> bool {
        (1..=MAX_CHANNELS).contains(&self.channels) && (MIN_RATE..=MAX_RATE).contains(&self.rate)
    }

    /// Bytes per frame.
    pub fn block(&self) -> usize {
        self.format.bytes() * self.channels as usize
    }

    /// The channel mask in effect.
    pub fn speakers(&self) -> u32 {
        if self.mask != 0 && self.mask.count_ones() == self.channels {
            self.mask
        } else {
            default_mask(self.channels)
        }
    }
}

/// Speaker position bits (ksmedia.h SPEAKER_*).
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

/// The usual mask for a channel count (KSAUDIO_SPEAKER_*): mono (centre), stereo, L R C, quad,
/// quad + centre, 5.1, 6.1, 7.1 surround; other counts take the low bits.
pub fn default_mask(channels: u32) -> u32 {
    match channels {
        1 => FC,
        2 => FL | FR,
        3 => FL | FR | FC,
        4 => FL | FR | BL | BR,
        5 => FL | FR | FC | BL | BR,
        6 => FL | FR | FC | LFE | BL | BR,
        7 => FL | FR | FC | LFE | BL | BR | BC,
        8 => FL | FR | FC | LFE | BL | BR | SL | SR,
        n if n >= 32 => u32::MAX,
        n => (1u32 << n) - 1,
    }
}

/// The mixing matrix (`out x in`, row-major) between two speaker layouts: a speaker present on
/// both sides is copied; a missing one is folded into the nearest present ones (centre into
/// left and right at -3 dB, surrounds and backs into the same side at -3 dB, LFE dropped when
/// downmixing); mono is the average of left and right (or every channel when neither exists);
/// rows are normalised so no output gain exceeds unity.
fn mix_matrix(input: &Shape, output: &Shape) -> Vec<f32> {
    let (ni, no) = (input.channels as usize, output.channels as usize);
    let mut m = vec![0f32; ni * no];
    let in_spk = speaker_list(input.speakers(), ni);
    let out_spk = speaker_list(output.speakers(), no);
    const H: f32 = std::f32::consts::FRAC_1_SQRT_2;
    if no == 1 {
        // mono: front left/right (or the centre, or all channels) averaged
        let pick: Vec<usize> = (0..ni).filter(|&i| in_spk[i] & (FL | FR) != 0).collect();
        let pick = if !pick.is_empty() {
            pick
        } else if let Some(c) = (0..ni).find(|&i| in_spk[i] & FC != 0) {
            vec![c]
        } else {
            (0..ni).collect()
        };
        for &i in &pick {
            m[i] = 1.0 / pick.len() as f32;
        }
        return m;
    }
    if ni == 1 {
        // mono into front left and right (or the centre, or every output)
        let targets: Vec<usize> = (0..no).filter(|&o| out_spk[o] & (FL | FR) != 0).collect();
        let targets = if !targets.is_empty() {
            targets
        } else {
            (0..no).collect()
        };
        for o in targets {
            m[o * ni] = 1.0;
        }
        return m;
    }
    for (i, &s) in in_spk.iter().enumerate() {
        if let Some(o) = out_spk.iter().position(|&t| t == s && s != 0) {
            m[o * ni + i] += 1.0;
            continue;
        }
        // Folded into speakers the output has: `first` takes the first present target of its
        // list, otherwise every present target of the list gets its gain.
        let (first, fold): (bool, &[(u32, f32)]) = match s {
            FC => (false, &[(FL, H), (FR, H)]),
            FLC => (true, &[(FL, 1.0), (FC, H)]),
            FRC => (true, &[(FR, 1.0), (FC, H)]),
            BL | SL => (true, &[(BL, 1.0), (SL, 1.0), (FL, H)]),
            BR | SR => (true, &[(BR, 1.0), (SR, 1.0), (FR, H)]),
            BC => (false, &[(BL, H), (BR, H), (SL, H), (SR, H)]),
            LFE => (false, &[]),
            _ => (false, &[(FL, H), (FR, H)]),
        };
        let mut hit = false;
        for &(t, g) in fold {
            if let Some(o) = out_spk.iter().position(|&x| x == t) {
                m[o * ni + i] += g;
                hit = true;
                if first {
                    break;
                }
            }
        }
        if !hit && s == BC {
            for (t, g) in [(FL, H * H), (FR, H * H)] {
                if let Some(o) = out_spk.iter().position(|&x| x == t) {
                    m[o * ni + i] += g;
                }
            }
        }
    }
    // normalise rows whose gain sum exceeds 1
    for o in 0..no {
        let sum: f32 = m[o * ni..(o + 1) * ni].iter().sum();
        if sum > 1.0 {
            for g in &mut m[o * ni..(o + 1) * ni] {
                *g /= sum;
            }
        }
    }
    m
}

/// The speaker bit of each channel, in order (channels beyond the mask: 0).
fn speaker_list(mask: u32, n: usize) -> Vec<u32> {
    let mut v: Vec<u32> = (0..32)
        .map(|b| 1u32 << b)
        .filter(|b| mask & b != 0)
        .take(n)
        .collect();
    v.resize(n, 0);
    v
}

fn bessel_i0(x: f64) -> f64 {
    let mut sum = 1.0;
    let mut term = 1.0;
    let q = x * x / 4.0;
    for k in 1..64 {
        term *= q / (k * k) as f64;
        sum += term;
        if term < sum * 1e-17 {
            break;
        }
    }
    sum
}

/// The interpolation filter: `(PHASES + 1) * taps` coefficients, phase-major. For an output
/// position `ipos + p / PHASES` (in input frames), tap `k` weights input frame
/// `ipos - half + 1 + k`, at distance `k - half + 1 - p / PHASES` from it.
struct Kernel {
    /// Taps per phase (2 * half).
    taps: usize,
    half: usize,
    table: Vec<f32>,
}

impl Kernel {
    fn new(in_rate: u32, out_rate: u32) -> Kernel {
        // Cutoff as a fraction of the input Nyquist frequency.
        let fc = CUTOFF * (out_rate as f64 / in_rate as f64).min(1.0);
        let half = ((ZERO_CROSSINGS as f64 / fc).ceil() as usize).max(1);
        let taps = 2 * half;
        let i0b = bessel_i0(KAISER_BETA);
        let mut table = vec![0f32; (PHASES + 1) * taps];
        for p in 0..=PHASES {
            let frac = p as f64 / PHASES as f64;
            for k in 0..taps {
                // tap k weights input frame (ipos - half + 1 + k); its distance from the
                // output position (ipos + frac) is:
                let t = (k as f64 - half as f64 + 1.0) - frac;
                let x = t / half as f64;
                let w = if x.abs() >= 1.0 {
                    0.0
                } else {
                    bessel_i0(KAISER_BETA * (1.0 - x * x).sqrt()) / i0b
                };
                let s = if t == 0.0 {
                    1.0
                } else {
                    (PI * fc * t).sin() / (PI * fc * t)
                };
                table[p * taps + k] = (fc * s * w) as f32;
            }
        }
        Kernel { taps, half, table }
    }
}

/// A conversion stream.
pub struct Resampler {
    input: Shape,
    output: Shape,
    mix: Option<Vec<f32>>,
    kernel: Option<Kernel>,
    /// Mixed input frames (output channel count), interleaved, from absolute frame `base`.
    buf: Vec<f32>,
    base: u64,
    /// Input frames taken so far.
    in_frames: u64,
    /// Output frames produced so far.
    out_frames: u64,
    draining: bool,
    /// Partial input frame bytes kept between pushes.
    carry: Vec<u8>,
}

/// Samples buffered at most, 64 MB (bounds memory for a caller that never takes output).
pub const MAX_BUFFERED_SAMPLES: usize = 1 << 24;
/// Largest downsampling ratio taken: the filter grows with it (16:1 keeps the table under 2 MB).
pub const MAX_DOWN_RATIO: u32 = 16;

impl Resampler {
    pub fn new(input: Shape, output: Shape) -> Option<Resampler> {
        if !input.valid()
            || !output.valid()
            || input.rate as u64 > output.rate as u64 * MAX_DOWN_RATIO as u64
        {
            return None;
        }
        let mix = (input.channels != output.channels || input.speakers() != output.speakers())
            .then(|| mix_matrix(&input, &output));
        let kernel = (input.rate != output.rate).then(|| Kernel::new(input.rate, output.rate));
        Some(Resampler {
            input,
            output,
            mix,
            kernel,
            buf: vec![],
            base: 0,
            in_frames: 0,
            out_frames: 0,
            draining: false,
            carry: vec![],
        })
    }

    pub fn input(&self) -> &Shape {
        &self.input
    }

    pub fn output(&self) -> &Shape {
        &self.output
    }

    /// Look-ahead in input frames (0 at equal rates).
    pub fn latency_frames(&self) -> usize {
        self.kernel.as_ref().map_or(0, |k| k.half)
    }

    /// Drops everything buffered and starts a new stream.
    pub fn reset(&mut self) {
        self.buf.clear();
        self.base = 0;
        self.in_frames = 0;
        self.out_frames = 0;
        self.draining = false;
        self.carry.clear();
    }

    /// Marks the end of the stream: the remaining output becomes available.
    pub fn drain(&mut self) {
        self.draining = true;
    }

    pub fn draining(&self) -> bool {
        self.draining
    }

    /// Input frames buffered.
    pub fn buffered(&self) -> usize {
        self.buf.len() / self.output.channels as usize
    }

    /// Takes input bytes (whole frames; a trailing partial frame is kept for the next push).
    /// Returns false (nothing taken) when the buffer bound would be exceeded.
    pub fn push(&mut self, data: &[u8]) -> bool {
        let block = self.input.block();
        let total = self.carry.len() + data.len();
        let frames = total / block;
        // bounded in samples (frames at the output channel count), the buffer's real size
        if (self.buffered() + frames).saturating_mul(self.output.channels as usize)
            > MAX_BUFFERED_SAMPLES
        {
            return false;
        }
        let mut bytes = std::mem::take(&mut self.carry);
        bytes.extend_from_slice(data);
        let whole = frames * block;
        let (ni, no) = (self.input.channels as usize, self.output.channels as usize);
        let ss = self.input.format.bytes();
        self.buf.reserve(frames * no);
        let mut frame = vec![0f32; ni];
        for f in bytes[..whole].chunks_exact(block) {
            for (c, v) in frame.iter_mut().enumerate() {
                *v = self.input.format.read(&f[c * ss..]);
            }
            match &self.mix {
                None => self.buf.extend_from_slice(&frame),
                Some(m) => {
                    for o in 0..no {
                        let row = &m[o * ni..(o + 1) * ni];
                        self.buf
                            .push(row.iter().zip(&frame).map(|(g, x)| g * x).sum::<f32>());
                    }
                }
            }
        }
        self.carry = bytes[whole..].to_vec();
        self.in_frames += frames as u64;
        true
    }

    /// Output frames the stream will produce in total once drained.
    fn total_out(&self) -> u64 {
        let (i, o) = (self.input.rate as u128, self.output.rate as u128);
        (((self.in_frames as u128) * o).div_ceil(i)) as u64
    }

    /// Output frames that can be produced now.
    pub fn available(&self) -> u64 {
        let Some(k) = &self.kernel else {
            return self.in_frames - self.out_frames;
        };
        if self.draining {
            return self.total_out() - self.out_frames;
        }
        // frame n needs input up to floor(n * in / out) + half
        if self.in_frames < k.half as u64 + 1 {
            return 0;
        }
        let last_pos = self.in_frames - k.half as u64; // positions < last_pos are ready
        let (i, o) = (self.input.rate as u128, self.output.rate as u128);
        // count of n with floor(n*i/o) < last_pos  <=>  n*i < last_pos*o
        let n = ((last_pos as u128) * o).div_ceil(i) as u64;
        n.min(self.total_out()).saturating_sub(self.out_frames)
    }

    /// Writes up to `dst.len() / output block` frames; returns the frames written.
    pub fn pull(&mut self, dst: &mut [u8]) -> usize {
        let block = self.output.block();
        let want = (dst.len() / block) as u64;
        let n = want.min(self.available()) as usize;
        if n == 0 {
            return 0;
        }
        let no = self.output.channels as usize;
        let ss = self.output.format.bytes();
        let fmt = self.output.format;
        match &self.kernel {
            None => {
                let start = ((self.out_frames - self.base) as usize) * no;
                for (f, out) in dst[..n * block].chunks_exact_mut(block).enumerate() {
                    for c in 0..no {
                        fmt.write(self.buf[start + f * no + c], &mut out[c * ss..]);
                    }
                }
                self.out_frames += n as u64;
                let drop = (self.out_frames - self.base) as usize;
                self.buf.drain(..drop * no);
                self.base = self.out_frames;
            }
            Some(k) => {
                let (ir, or) = (self.input.rate as u128, self.output.rate as u128);
                let frames_buf = (self.buf.len() / no) as i64;
                let mut acc = vec![0f32; no];
                for (j, out) in dst[..n * block].chunks_exact_mut(block).enumerate() {
                    let on = (self.out_frames + j as u64) as u128;
                    let ipos = (on * ir / or) as i64;
                    let rem = (on * ir % or) as f64 / or as f64;
                    let pf = rem * PHASES as f64;
                    let p = (pf as usize).min(PHASES - 1);
                    let a = (pf - p as f64) as f32;
                    let t0 = &k.table[p * k.taps..(p + 1) * k.taps];
                    let t1 = &k.table[(p + 1) * k.taps..(p + 2) * k.taps];
                    acc.iter_mut().for_each(|v| *v = 0.0);
                    let first = ipos - k.half as i64 + 1;
                    for t in 0..k.taps {
                        let abs = first + t as i64;
                        let idx = abs - self.base as i64;
                        if abs < 0 || idx < 0 || idx >= frames_buf {
                            continue; // before the stream, or past its end (drained): silence
                        }
                        let g = t0[t] + a * (t1[t] - t0[t]);
                        let fr = &self.buf[idx as usize * no..idx as usize * no + no];
                        for c in 0..no {
                            acc[c] += g * fr[c];
                        }
                    }
                    for c in 0..no {
                        fmt.write(acc[c], &mut out[c * ss..]);
                    }
                }
                self.out_frames += n as u64;
                // keep from the first input frame the next output needs
                let next = (self.out_frames as u128 * ir / or) as i64 - k.half as i64 + 1;
                let keep_from = next.max(0) as u64;
                if keep_from > self.base {
                    let drop = ((keep_from - self.base) as usize).min(frames_buf as usize);
                    self.buf.drain(..drop * no);
                    self.base += drop as u64;
                }
            }
        }
        n
    }

    /// The stream is fully drained (everything produced).
    pub fn finished(&self) -> bool {
        self.draining && self.available() == 0
    }

    /// Ends a drained stream so a new one can start (keeps the formats).
    pub fn end_drain(&mut self) {
        self.reset();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shape(format: SampleFormat, channels: u32, rate: u32) -> Shape {
        Shape {
            format,
            channels,
            rate,
            mask: 0,
        }
    }

    fn sine(rate: u32, freq: f64, frames: usize, channels: usize) -> Vec<u8> {
        let mut v = vec![];
        for n in 0..frames {
            let x = (2.0 * PI * freq * n as f64 / rate as f64).sin() as f32 * 0.5;
            for _ in 0..channels {
                v.extend_from_slice(&x.to_le_bytes());
            }
        }
        v
    }

    fn run(r: &mut Resampler, data: &[u8], chunk: usize) -> Vec<u8> {
        let mut out = vec![];
        let mut buf = vec![0u8; 4096 * r.output().block()];
        for c in data.chunks(chunk) {
            assert!(r.push(c));
            loop {
                let n = r.pull(&mut buf);
                if n == 0 {
                    break;
                }
                out.extend_from_slice(&buf[..n * r.output().block()]);
            }
        }
        r.drain();
        loop {
            let n = r.pull(&mut buf);
            if n == 0 {
                break;
            }
            out.extend_from_slice(&buf[..n * r.output().block()]);
        }
        assert!(r.finished());
        out
    }

    fn f32s(b: &[u8]) -> Vec<f32> {
        b.as_chunks::<4>()
            .0
            .iter()
            .map(|c| f32::from_le_bytes(*c))
            .collect()
    }

    #[test]
    fn output_length_is_exact() {
        for (i, o) in [
            (22050, 44100),
            (44100, 48000),
            (48000, 44100),
            (96000, 8000),
            (8000, 96000),
        ] {
            let mut r = Resampler::new(
                shape(SampleFormat::F32, 2, i),
                shape(SampleFormat::I16, 2, o),
            )
            .unwrap();
            let data = sine(i, 440.0, 22491, 2);
            let out = run(&mut r, &data, 1000 * 8 + 4);
            let frames = out.len() / 4;
            assert_eq!(
                frames as u64,
                (22491u64 * o as u64).div_ceil(i as u64),
                "{i}->{o}"
            );
        }
    }

    #[test]
    fn sine_is_preserved_and_not_delayed() {
        // 1 kHz at 44.1 kHz -> 48 kHz: compare with the ideal sine at the output rate.
        let (i, o) = (44100u32, 48000u32);
        let mut r = Resampler::new(
            shape(SampleFormat::F32, 1, i),
            shape(SampleFormat::F32, 1, o),
        )
        .unwrap();
        let data = sine(i, 1000.0, 44100, 1);
        let out = f32s(&run(&mut r, &data, 333 * 4));
        let mut err = 0f64;
        let mut cnt = 0;
        for (n, &y) in out.iter().enumerate().skip(200).take(40000) {
            let x = (2.0 * PI * 1000.0 * n as f64 / o as f64).sin() * 0.5;
            err = err.max((x - y as f64).abs());
            cnt += 1;
        }
        assert!(cnt > 1000);
        assert!(err < 1e-3, "max error {err}");
    }

    #[test]
    fn rejects_aliases_when_downsampling() {
        // 20 kHz at 48 kHz -> 16 kHz (Nyquist 8 kHz): must be removed.
        let mut r = Resampler::new(
            shape(SampleFormat::F32, 1, 48000),
            shape(SampleFormat::F32, 1, 16000),
        )
        .unwrap();
        let data = sine(48000, 20000.0, 48000, 1);
        let out = f32s(&run(&mut r, &data, 4800 * 4));
        let peak = out[200..out.len() - 200]
            .iter()
            .fold(0f32, |m, v| m.max(v.abs()));
        assert!(peak < 3e-5, "alias peak {peak}");
    }

    #[test]
    fn equal_rates_pass_through() {
        let mut r = Resampler::new(
            shape(SampleFormat::I16, 2, 44100),
            shape(SampleFormat::I16, 2, 44100),
        )
        .unwrap();
        let data: Vec<u8> = (0..4000u32)
            .flat_map(|v| (v as i16).to_le_bytes())
            .collect();
        assert_eq!(run(&mut r, &data, 333), data);
        assert_eq!(r.latency_frames(), 0);
    }

    #[test]
    fn formats_round_trip() {
        for f in [
            SampleFormat::U8,
            SampleFormat::I16,
            SampleFormat::I24,
            SampleFormat::I32,
            SampleFormat::F32,
            SampleFormat::F64,
        ] {
            let mut b = [0u8; 8];
            for v in [-1.0f32, -0.5, 0.0, 0.25, 0.99] {
                f.write(v, &mut b);
                let back = f.read(&b);
                let tol = if f == SampleFormat::U8 { 0.01 } else { 1e-4 };
                assert!((back - v).abs() <= tol, "{f:?} {v} {back}");
            }
        }
        // saturation
        let mut b = [0u8; 2];
        SampleFormat::I16.write(2.0, &mut b);
        assert_eq!(i16::from_le_bytes(b), 32767);
        SampleFormat::I16.write(f32::NAN, &mut b);
        assert_eq!(i16::from_le_bytes(b), 0);
    }

    #[test]
    fn channel_mixing() {
        let mono = |v: f32| v.to_le_bytes().to_vec();
        // stereo -> mono averages
        let mut r = Resampler::new(
            shape(SampleFormat::F32, 2, 8000),
            shape(SampleFormat::F32, 1, 8000),
        )
        .unwrap();
        let mut d = mono(0.5);
        d.extend(mono(0.25));
        assert_eq!(f32s(&run(&mut r, &d, 8)), [0.375]);
        // mono -> stereo duplicates
        let mut r = Resampler::new(
            shape(SampleFormat::F32, 1, 8000),
            shape(SampleFormat::F32, 2, 8000),
        )
        .unwrap();
        assert_eq!(f32s(&run(&mut r, &mono(0.5), 4)), [0.5, 0.5]);
        // 5.1 -> stereo: no output exceeds unity gain
        let mut r = Resampler::new(
            shape(SampleFormat::F32, 6, 8000),
            shape(SampleFormat::F32, 2, 8000),
        )
        .unwrap();
        let d: Vec<u8> = (0..6).flat_map(|_| 1.0f32.to_le_bytes()).collect();
        for v in f32s(&run(&mut r, &d, 24)) {
            assert!(v <= 1.0001 && v > 0.5, "{v}");
        }
    }

    #[test]
    fn bounds() {
        assert!(
            Resampler::new(
                shape(SampleFormat::F32, 0, 8000),
                shape(SampleFormat::F32, 1, 8000)
            )
            .is_none()
        );
        assert!(
            Resampler::new(
                shape(SampleFormat::F32, 1, 10),
                shape(SampleFormat::F32, 1, 8000)
            )
            .is_none()
        );
        assert!(
            Resampler::new(
                shape(SampleFormat::F32, 33, 8000),
                shape(SampleFormat::F32, 1, 8000)
            )
            .is_none()
        );
        // ratios beyond 16:1 down are refused; 16:1 stays exact in length
        assert!(
            Resampler::new(
                shape(SampleFormat::I16, 1, MAX_RATE),
                shape(SampleFormat::I16, 1, MIN_RATE)
            )
            .is_none()
        );
        let mut r = Resampler::new(
            shape(SampleFormat::I16, 1, 128_000),
            shape(SampleFormat::I16, 1, 8000),
        )
        .unwrap();
        let d = vec![0u8; 2 * 1600];
        assert_eq!(run(&mut r, &d, 1000).len() / 2, 100);
        // a push beyond the buffer bound is refused whole
        let mut r = Resampler::new(
            shape(SampleFormat::U8, 1, 8000),
            shape(SampleFormat::F32, 32, 8000),
        )
        .unwrap();
        assert!(!r.push(&vec![0u8; MAX_BUFFERED_SAMPLES / 32 + 1]));
        assert_eq!(r.buffered(), 0);
    }

    #[test]
    fn partial_frames_carry_over() {
        let mut r = Resampler::new(
            shape(SampleFormat::I16, 2, 8000),
            shape(SampleFormat::I16, 2, 8000),
        )
        .unwrap();
        let data: Vec<u8> = (0..400u32).map(|v| v as u8).collect();
        assert_eq!(run(&mut r, &data, 3), data);
    }
}

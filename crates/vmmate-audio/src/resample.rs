//! Sample-rate conversion for the shared-mode mixer: a polyphase windowed-sinc filter (16 taps,
//! 256 phases with linear interpolation between neighbouring phases, Blackman-Harris window,
//! cut-off below the lower Nyquist frequency), run on interleaved f32 frames of the device's
//! channel count. Arbitrary and changing ratios (IAudioClockAdjustment::SetSampleRate) keep their
//! state; the position is a 32.32 fixed-point input frame index.

pub const TAPS: usize = 16;
const PHASES: usize = 256;
/// frames of delay the filter adds (its centre)
pub const DELAY: usize = TAPS / 2 - 1;

pub struct Resampler {
    channels: usize,
    /// input frames waiting (interleaved), the first one at `pos`'s integer part 0
    hist: Vec<f32>,
    /// position of the next output in `hist` (32.32 fixed point)
    pos: u64,
    /// input frames per output frame (32.32)
    step: u64,
    /// (PHASES + 1) x TAPS coefficients for the current cut-off
    table: Vec<f32>,
    cutoff: f32,
}

fn bh_window(x: f64) -> f64 {
    // Blackman-Harris over x in [0, 1]
    let t = 2.0 * std::f64::consts::PI * x;
    0.35875 - 0.48829 * t.cos() + 0.14128 * (2.0 * t).cos() - 0.01168 * (3.0 * t).cos()
}

/// The (PHASES + 1) x TAPS coefficients for `cutoff` (allocates, ~4k sinc terms: built outside any
/// lock the mixer takes, then installed with [`Resampler::set_ratio_with`]).
pub fn make_table(cutoff: f32) -> Vec<f32> {
    let cutoff = cutoff as f64;
    let mut t = vec![0f32; (PHASES + 1) * TAPS];
    for p in 0..=PHASES {
        let frac = p as f64 / PHASES as f64;
        let mut sum = 0.0;
        let row = &mut t[p * TAPS..(p + 1) * TAPS];
        let mut tmp = [0f64; TAPS];
        for (k, c) in tmp.iter_mut().enumerate() {
            // tap k is the input at offset k - DELAY from the output's integer position
            let x = k as f64 - DELAY as f64 - frac;
            let s = if x.abs() < 1e-12 {
                1.0
            } else {
                let a = std::f64::consts::PI * x * cutoff;
                a.sin() / a
            };
            let w = bh_window((x + TAPS as f64 / 2.0) / TAPS as f64);
            *c = s * w.max(0.0);
            sum += *c;
        }
        for (r, c) in row.iter_mut().zip(tmp) {
            *r = (c / sum) as f32;
        }
    }
    t
}

/// The filter's cut-off for a ratio: below the lower of the two Nyquist frequencies, with a little
/// room for the transition.
pub fn cutoff_for(in_rate: f64, out_rate: f64) -> f32 {
    let ratio = in_rate / out_rate;
    (if ratio > 1.0 { 1.0 / ratio } else { 1.0 } * 0.97) as f32
}

impl Resampler {
    pub fn new(channels: usize, in_rate: f64, out_rate: f64) -> Resampler {
        let mut hist = Vec::with_capacity((2 * crate::mix::CHUNK + 2 * TAPS) * channels);
        hist.resize(DELAY * channels, 0.0);
        let mut r = Resampler {
            channels,
            hist,
            pos: 0,
            step: 1 << 32,
            table: Vec::new(),
            cutoff: 0.0,
        };
        r.set_ratio(in_rate, out_rate);
        r
    }

    /// Changes the conversion ratio, keeping the filter's state (builds a table if the cut-off
    /// moves: allocates).
    pub fn set_ratio(&mut self, in_rate: f64, out_rate: f64) {
        let cutoff = cutoff_for(in_rate, out_rate);
        let mut table = self
            .needs_table(cutoff)
            .then(|| (cutoff, make_table(cutoff)));
        let done = self.set_ratio_with(in_rate, out_rate, &mut table);
        debug_assert!(done);
    }

    /// Whether a ratio with `cutoff` needs another coefficient table.
    pub fn needs_table(&self, cutoff: f32) -> bool {
        (cutoff - self.cutoff).abs() > 1e-4
    }

    /// Changes the ratio without allocating: a table the new cut-off needs comes in `table`
    /// (cut-off, coefficients from [`make_table`]); the replaced one goes back out in `table` for
    /// the caller to drop. False (nothing changed) when a table is needed and `table` is not it.
    pub fn set_ratio_with(
        &mut self,
        in_rate: f64,
        out_rate: f64,
        table: &mut Option<(f32, Vec<f32>)>,
    ) -> bool {
        let cutoff = cutoff_for(in_rate, out_rate);
        if self.needs_table(cutoff) {
            match table.take() {
                Some((c, t)) if (c - cutoff).abs() <= 1e-4 => {
                    let old = std::mem::replace(&mut self.table, t);
                    *table = Some((self.cutoff, old));
                    self.cutoff = c;
                }
                other => {
                    *table = other;
                    return false;
                }
            }
        }
        self.step = ((in_rate / out_rate) * 4_294_967_296.0).round().max(1.0) as u64;
        true
    }

    pub fn cutoff(&self) -> f32 {
        self.cutoff
    }

    /// Input frames to add before `out_frames` outputs can be made.
    pub fn input_needed(&self, out_frames: usize) -> usize {
        if out_frames == 0 {
            return 0;
        }
        let last = (self.pos + self.step * (out_frames as u64 - 1)) >> 32;
        let have = self.hist.len() / self.channels;
        (last as usize + TAPS).saturating_sub(have)
    }

    /// Appends input frames (interleaved, `channels` per frame).
    pub fn push(&mut self, frames: &[f32]) {
        self.hist.extend_from_slice(frames);
    }

    /// Makes up to `out.len() / channels` frames and ADDS them into `out`; returns the count.
    pub fn produce_add(&mut self, out: &mut [f32]) -> usize {
        let ch = self.channels;
        let have = self.hist.len() / ch;
        let want = out.len() / ch;
        let mut made = 0;
        let mut h = [0f32; TAPS];
        while made < want {
            let base = (self.pos >> 32) as usize;
            if base + TAPS > have {
                break;
            }
            let f = (self.pos & 0xffff_ffff) as u32;
            let ph = (f >> 24) as usize; // 256 phases
            let a = ((f & 0x00ff_ffff) as f32) * (1.0 / 16_777_216.0);
            let c0 = &self.table[ph * TAPS..(ph + 1) * TAPS];
            let c1 = &self.table[(ph + 1) * TAPS..(ph + 2) * TAPS];
            for k in 0..TAPS {
                h[k] = c0[k] + a * (c1[k] - c0[k]);
            }
            let src = &self.hist[base * ch..(base + TAPS) * ch];
            let dst = &mut out[made * ch..(made + 1) * ch];
            if ch == 2 {
                let (mut l, mut r) = (0f32, 0f32);
                for k in 0..TAPS {
                    l += h[k] * src[2 * k];
                    r += h[k] * src[2 * k + 1];
                }
                dst[0] += l;
                dst[1] += r;
            } else {
                for (c, d) in dst.iter_mut().enumerate() {
                    let mut acc = 0f32;
                    for k in 0..TAPS {
                        acc += h[k] * src[k * ch + c];
                    }
                    *d += acc;
                }
            }
            made += 1;
            self.pos += self.step;
        }
        // drop the frames no later output needs
        let drop = ((self.pos >> 32) as usize).min(have);
        if drop > 0 {
            self.hist.drain(..drop * ch);
            self.pos -= (drop as u64) << 32;
        }
        made
    }

    /// Back to the start state (Reset): silence history, position 0.
    pub fn clear(&mut self) {
        self.hist.clear();
        self.hist.resize(DELAY * self.channels, 0.0);
        self.pos = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(in_rate: f64, out_rate: f64, freq: f64) -> Vec<f32> {
        let mut r = Resampler::new(1, in_rate, out_rate);
        let mut out = Vec::new();
        let mut t = 0usize;
        for _ in 0..200 {
            let mut buf = vec![0f32; 480];
            let need = r.input_needed(480);
            let input: Vec<f32> = (t..t + need)
                .map(|i| (2.0 * std::f64::consts::PI * freq * i as f64 / in_rate).sin() as f32)
                .collect();
            t += need;
            r.push(&input);
            assert_eq!(r.produce_add(&mut buf), 480);
            out.extend(buf);
        }
        out
    }

    #[test]
    fn dc_gain_is_one() {
        let mut r = Resampler::new(2, 44100.0, 48000.0);
        let need = r.input_needed(100);
        r.push(&vec![0.5; need * 2]);
        let mut out = vec![0f32; 200];
        assert_eq!(r.produce_add(&mut out), 100);
        for v in &out[40..] {
            assert!((v - 0.5).abs() < 1e-3, "{v}");
        }
    }

    #[test]
    fn sine_keeps_frequency_and_level() {
        for (a, b) in [
            (44100.0, 48000.0),
            (48000.0, 44100.0),
            (22050.0, 48000.0),
            (96000.0, 48000.0),
        ] {
            let out = run(a, b, 1000.0);
            let tail = &out[4800..];
            let peak = tail.iter().fold(0f32, |m, v| m.max(v.abs()));
            assert!((peak - 1.0).abs() < 0.02, "{a}->{b} peak {peak}");
            // compare against an ideal 1 kHz sine at the output rate, best phase over the delay
            let rms_err = (0..64)
                .map(|lag| {
                    let mut e = 0.0f64;
                    for (i, v) in tail.iter().enumerate().take(4000) {
                        let ideal = (2.0
                            * std::f64::consts::PI
                            * 1000.0
                            * ((i + 4800) as f64 - lag as f64 * 0.25)
                            / b)
                            .sin();
                        e += (ideal - *v as f64).powi(2);
                    }
                    (e / 4000.0).sqrt()
                })
                .fold(f64::MAX, f64::min);
            assert!(rms_err < 0.01, "{a}->{b} rms error {rms_err}");
        }
    }

    #[test]
    fn consumes_at_the_ratio() {
        let mut r = Resampler::new(1, 44100.0, 48000.0);
        let mut total_in = 0;
        for _ in 0..1000 {
            let need = r.input_needed(480);
            total_in += need;
            r.push(&vec![0.0; need]);
            let mut o = vec![0f32; 480];
            r.produce_add(&mut o);
        }
        let expect = 480_000.0 * 44100.0 / 48000.0;
        assert!(
            (total_in as f64 - expect).abs() < 32.0,
            "{total_in} vs {expect}"
        );
    }
}

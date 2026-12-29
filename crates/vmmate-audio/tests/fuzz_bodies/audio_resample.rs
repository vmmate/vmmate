// SPDX-License-Identifier: LGPL-2.1-or-later (licenses/COPYING.LGPLv2.1)
// The audio_resample fuzz entry point, shared by fuzz_targets/audio_resample.rs (libFuzzer) and
// tests/fuzz_bodies/main.rs (the host driver over fixed seeds). The bytes are a sequence of the
// mixer's resampler calls with the application's rates (Initialize's nSamplesPerSec, or
// IAudioClockAdjustment::SetSampleRate's float) against device rates CoreAudio reports.
use vmmate_audio::format::MAX_RATE;
use vmmate_audio::resample::*;

struct Bytes<'a>(&'a [u8]);

impl Bytes<'_> {
    fn u8(&mut self) -> Option<u8> {
        let (&b, rest) = self.0.split_first()?;
        self.0 = rest;
        Some(b)
    }
    fn u32(&mut self) -> Option<u32> {
        let b = self.0.get(..4)?;
        let v = u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
        self.0 = &self.0[4..];
        Some(v)
    }
}

/// An application's input rate: SetSampleRate's validation (finite, > 0, <= MAX_RATE) or an
/// Initialize rate (1..=MAX_RATE).
fn app_rate(b: &mut Bytes) -> Option<f64> {
    let raw = b.u32()?;
    if raw & 1 == 0 {
        Some(f64::from(raw >> 1 & 0xf_ffff).clamp(1.0, f64::from(MAX_RATE)))
    } else {
        let f = f32::from_bits(raw);
        (f.is_finite() && f > 0.0 && f <= MAX_RATE as f32).then_some(f64::from(f))
    }
}

/// A device rate: 8 kHz to MAX_RATE.
fn dev_rate(b: &mut Bytes) -> Option<f64> {
    Some(f64::from(b.u32()? % (MAX_RATE - 7999) + 8000))
}

pub fn run(data: &[u8]) {
    let mut b = Bytes(data);
    let Some(ch) = b.u8().map(|c| usize::from(c % 8) + 1) else {
        return;
    };
    let (Some(mut inr), Some(mut outr)) = (app_rate(&mut b), dev_rate(&mut b)) else {
        return;
    };
    let mut r = Resampler::new(ch, inr, outr);
    let mut phase = 0f32;
    // the ratio of the last output made: the next output's input position may lie up to that
    // many frames past the input pushed so far (frames the stream still owes)
    let mut last_ratio = 0f64;
    for _ in 0..64 {
        let Some(op) = b.u8() else { break };
        match op % 5 {
            0 => {
                let (Some(i), Some(o)) = (app_rate(&mut b), dev_rate(&mut b)) else {
                    break;
                };
                r.set_ratio(i, o);
                assert!((r.cutoff() - cutoff_for(i, o)).abs() <= 1e-4);
                (inr, outr) = (i, o);
            }
            1 => {
                // the mixer's lock-free step: a table built beforehand, or a wrong one
                let (Some(i), Some(o)) = (app_rate(&mut b), dev_rate(&mut b)) else {
                    break;
                };
                let want = cutoff_for(i, o);
                let wrong = op & 0x80 != 0;
                let c = if wrong { 0.5 * want - 0.01 } else { want };
                let needed = r.needs_table(want);
                let mut t = Some((c, make_table(c)));
                let before = r.cutoff();
                let done = r.set_ratio_with(i, o, &mut t);
                if needed && wrong {
                    assert!(!done && r.cutoff() == before, "a wrong table was installed");
                } else {
                    assert!(done);
                    (inr, outr) = (i, o);
                }
            }
            2 | 3 => {
                let n = usize::from(b.u8().unwrap_or(1)) + 1;
                let need = r.input_needed(n);
                // never more than the ratio's frames, the last step's carry and the taps
                let bound = (((n - 1) as f64) * inr / outr).ceil() as usize
                    + last_ratio.ceil() as usize
                    + TAPS
                    + 2;
                assert!(need <= bound, "{need} frames for {n} at {inr}/{outr}");
                let short = op % 5 == 3 && need > 0;
                let give = if short { need - 1 } else { need };
                let mut input = Vec::with_capacity(give * ch);
                for _ in 0..give * ch {
                    phase += 0.37;
                    input.push(phase.sin());
                }
                r.push(&input);
                let mut out = vec![0f32; n * ch];
                let made = r.produce_add(&mut out);
                if made > 0 {
                    last_ratio = inr / outr;
                }
                if short {
                    assert!(made < n, "made {made} of {n} with one frame missing");
                } else {
                    assert_eq!(made, n, "input_needed({n}) = {need} was not enough");
                }
                assert!(
                    out.iter().all(|v| v.is_finite() && v.abs() <= 4.0),
                    "output out of range"
                );
                if !short {
                    assert_eq!(r.input_needed(0), 0);
                }
            }
            _ => {
                r.clear();
                last_ratio = 0.0;
            }
        }
    }
}

// SPDX-License-Identifier: LGPL-2.1-or-later (licenses/COPYING.LGPLv2.1)
// The audio_format fuzz entry point, shared by fuzz_targets/audio_format.rs (libFuzzer) and
// tests/fuzz_bodies/main.rs (the host driver over fixed seeds). The bytes are an application's
// WAVEFORMATEX or WAVEFORMATEXTENSIBLE (40 bytes, zero-padded: mmdevapi has checked the
// structure's size), then the device's layout, then sample data in that format.
use vmmate_audio::abi::WaveFormatExtensible;
use vmmate_audio::format::*;

const EXT: usize = std::mem::size_of::<WaveFormatExtensible>();

pub fn run(data: &[u8]) {
    let mut buf = [0u8; EXT];
    let n = data.len().min(EXT);
    buf[..n].copy_from_slice(&data[..n]);
    let rest = &data[n..];
    // SAFETY: buf holds a whole WAVEFORMATEXTENSIBLE, whatever the tag says
    let Ok(f) = (unsafe { parse(buf.as_ptr().cast()) }) else {
        return;
    };
    assert!(f.channels >= 1 && f.channels <= MAX_CHANNELS);
    assert!(f.rate >= 1 && f.rate <= MAX_RATE);
    assert_eq!(
        f.block_align as usize,
        f.channels as usize * f.sample.bytes()
    );
    let (dev, samples) = rest.split_at(rest.len().min(5));
    let mut d = [0u8; 5];
    d[..dev.len()].copy_from_slice(dev);
    let dev_ch = u32::from(d[0]) % MAX_CHANNELS + 1;
    let dev_mask = u32::from_le_bytes([d[1], d[2], d[3], d[4]]);

    // an accepted format decodes into exactly frames x channels floats
    let cs = f.channels as usize;
    let frames = (samples.len() / f.block_align as usize).min(4096);
    let mut dec = vec![f32::NAN; frames * cs];
    decode(f.sample, samples, &mut dec);
    let integer = !matches!(f.sample, Sample::F32 | Sample::F64);
    for (i, v) in dec.iter().enumerate() {
        if integer {
            assert!(
                (-1.0..=1.0).contains(v),
                "{:?} sample {i} decoded to {v}",
                f.sample
            );
        }
    }
    let one = |b: &[u8]| {
        let mut o = [0f32];
        decode(f.sample, b, &mut o);
        o[0]
    };
    let s = silence_byte(f.sample);
    let sil = one(&[s; 8]);
    assert!(sil.abs() < 1e-3, "{:?} silence decodes to {sil}", f.sample);
    if let (Sample::MuLaw | Sample::ALaw, Some(&b)) = (f.sample, samples.first()) {
        // G.711: the top bit is the sign
        assert_eq!(one(&[b]), -one(&[b ^ 0x80]), "{:?} {b:#x}", f.sample);
    }
    if let (Sample::I16, Some(c)) = (f.sample, samples.get(..2)) {
        assert_eq!(
            one(c),
            f32::from(i16::from_le_bytes([c[0], c[1]])) / 32768.0
        );
    }

    // the stream's channels onto the device's
    let m = channel_matrix(f.channels, f.mask, dev_ch, dev_mask);
    let dc = dev_ch as usize;
    assert_eq!(m.len(), cs * dc);
    assert!(
        m.iter().all(|g| (0.0..=1.0).contains(g)),
        "matrix gain out of range"
    );
    if f.channels == dev_ch && f.mask == dev_mask {
        for (i, g) in m.iter().enumerate() {
            assert_eq!(
                *g,
                f32::from(i / dc == i % dc),
                "same layout is not one to one"
            );
        }
    }
    // a mono stream (its one speaker: the mask's lowest bit, FC by default) on a stereo device
    let centre = f.mask == 0 || f.mask & f.mask.wrapping_neg() == 4;
    if cs == 1 && dc == 2 && dev_mask == 3 && centre {
        assert_eq!(
            (m[0], m[1]),
            (1.0, 1.0),
            "mono centre misses the front pair"
        );
    }
    // mixed the way State::pull's general path mixes
    let mut out = vec![0f32; frames * dc];
    for (o, i) in out.chunks_exact_mut(dc).zip(dec.chunks_exact(cs)) {
        for (j, od) in o.iter_mut().enumerate() {
            *od = i.iter().enumerate().map(|(k, v)| v * m[k * dc + j]).sum();
        }
    }
    if integer {
        assert!(out.iter().all(|v| v.is_finite() && v.abs() <= cs as f32));
    }
}

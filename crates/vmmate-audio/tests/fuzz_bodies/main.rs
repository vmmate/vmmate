// SPDX-License-Identifier: LGPL-2.1-or-later (licenses/COPYING.LGPLv2.1)
//! The fuzz bodies (the code cargo-fuzz runs from ../../fuzz/fuzz_targets) on fixed seeds, so the
//! host tests keep them compiling and catch a regression of their invariants without libFuzzer.

mod audio_format {
    include!("audio_format.rs");
}
mod audio_resample {
    include!("audio_resample.rs");
}

fn xorshift(seed: &mut u64) -> u8 {
    *seed ^= *seed << 13;
    *seed ^= *seed >> 7;
    *seed ^= *seed << 17;
    *seed as u8
}

/// WAVEFORMATEX(TENSIBLE) bytes, the device layout and some samples.
fn wfx(tag: u16, ch: u16, rate: u32, bits: u16, ext: Option<(u16, u32)>) -> Vec<u8> {
    let ba = ch * bits / 8;
    let mut v = vec![];
    v.extend_from_slice(&(if ext.is_some() { 0xfffe } else { tag }).to_le_bytes());
    v.extend_from_slice(&ch.to_le_bytes());
    v.extend_from_slice(&rate.to_le_bytes());
    v.extend_from_slice(&(rate * u32::from(ba)).to_le_bytes());
    v.extend_from_slice(&ba.to_le_bytes());
    v.extend_from_slice(&bits.to_le_bytes());
    v.extend_from_slice(&(if ext.is_some() { 22u16 } else { 0 }).to_le_bytes());
    match ext {
        Some((sub, mask)) => {
            v.extend_from_slice(&bits.to_le_bytes());
            v.extend_from_slice(&mask.to_le_bytes());
            v.extend_from_slice(&sub.to_le_bytes());
            v.extend_from_slice(&[0, 0, 0, 0, 0x10, 0, 0x80, 0, 0, 0xaa, 0, 0x38, 0x9b, 0x71]);
        }
        None => v.resize(40, 0),
    }
    v
}

fn formats() -> Vec<Vec<u8>> {
    let mut out = vec![];
    for (tag, ch, rate, bits, ext) in [
        (1u16, 2u16, 44100u32, 16u16, None),
        (1, 1, 8000, 8, None),
        (1, 2, 48000, 24, None),
        (1, 6, 96000, 32, None),
        (3, 2, 48000, 32, None),
        (3, 1, 22050, 64, None),
        (7, 1, 8000, 8, None),
        (6, 2, 8000, 8, None),
        (0, 6, 48000, 32, Some((3, 0x3f))),
        (0, 8, 48000, 16, Some((1, 0x63f))),
        (0, 1, 48000, 16, Some((1, 0x4))),
        (0, 32, 768000, 8, Some((1, 0))),
    ] {
        for dev in [
            [1u8, 3, 0, 0, 0],
            [5, 0x3f, 0, 0, 0],
            [0, 0, 0, 0, 0],
            [ch as u8 - 1, 0x3f, 6, 0, 0],
        ] {
            let mut v = wfx(tag, ch, rate, bits, ext);
            v.extend_from_slice(&dev);
            v.extend((0..ch as usize * bits as usize / 8 * 9).map(|i| (i * 37) as u8));
            out.push(v);
        }
    }
    out
}

fn sequences() -> Vec<Vec<u8>> {
    let rate = |r: u32| (r << 1).to_le_bytes();
    let float = |f: f32| (f.to_bits() | 1).to_le_bytes();
    let dev = |r: u32| (r - 8000).to_le_bytes();
    let mut out = vec![];
    for (ch, i, o) in [
        (2u8, rate(44100), dev(48000)),
        (1, rate(48000), dev(44100)),
        (5, float(22050.5), dev(96000)),
        (0, rate(768000), dev(8000)),
        (7, float(1e-6), dev(48000)),
    ] {
        let mut v = vec![ch];
        v.extend_from_slice(&i);
        v.extend_from_slice(&o);
        // produce, short produce, produce, then set_ratio (its rates follow)
        v.extend_from_slice(&[2, 200, 3, 17, 2, 255, 0]);
        v.extend_from_slice(&rate(48000));
        v.extend_from_slice(&dev(48000));
        v.extend_from_slice(&[2, 100, 1]);
        v.extend_from_slice(&rate(11025));
        v.extend_from_slice(&dev(48000));
        v.extend_from_slice(&[0x81]);
        v.extend_from_slice(&rate(96000));
        v.extend_from_slice(&dev(44100));
        v.extend_from_slice(&[2, 50, 3, 60, 4, 2, 255]);
        out.push(v);
    }
    out
}

fn mutate_all(seeds: &[Vec<u8>], run: fn(&[u8]), skip: usize) {
    let mut seed = 0x9e37_79b9_7f4a_7c15u64;
    for s in seeds {
        run(s);
        for n in 0..s.len() {
            run(&s[..n]);
        }
        for _ in 0..300 {
            let mut x = s.clone();
            let i = skip.min(x.len() - 1)
                + usize::from(xorshift(&mut seed)) % (x.len() - skip.min(x.len() - 1));
            x[i] = xorshift(&mut seed);
            run(&x);
        }
    }
}

#[test]
fn audio_format_seeds() {
    mutate_all(&formats(), audio_format::run, 0);
}

#[test]
fn audio_resample_seeds() {
    mutate_all(&sequences(), audio_resample::run, 0);
}

/// The seed corpus for cargo-fuzz: VMMATE_FUZZ_SEEDS=<dir> writes <dir>/<target>/<n>.
#[test]
fn write_seeds() {
    let Some(dir) = std::env::var_os("VMMATE_FUZZ_SEEDS") else {
        return;
    };
    let dir = std::path::Path::new(&dir);
    for (t, seeds) in [("audio_format", formats()), ("audio_resample", sequences())] {
        let d = dir.join(t);
        std::fs::create_dir_all(&d).unwrap();
        for (i, s) in seeds.iter().enumerate() {
            std::fs::write(d.join(format!("seed-{i}")), s).unwrap();
        }
    }
}

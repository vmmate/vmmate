//! The AAC decoder on AudioToolbox against FFmpeg's float decoder (local oracle, clips from
//! tests/media/make-clips.sh): every ADTS frame decodes to 1024 frames and the signal matches to
//! within rounding (signal-to-noise ratio), and a 5.1 stream downmixes to stereo.
#![cfg(target_os = "macos")]

use std::path::PathBuf;
use vmmate_media::aac::adts_header;
use vmmate_media::at::{AtAac, Sample};

fn clips() -> PathBuf {
    std::env::var_os("VMMATE_MEDIA_CLIPS")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(std::env::var("HOME").unwrap()).join(".vmmate/cache/media-clips")
        })
}

fn decode(data: &[u8], channels: Option<u32>, sample: Sample) -> (Vec<u8>, u32) {
    let first = adts_header(data).expect("ADTS");
    let ch = channels.unwrap_or_else(|| first.config.channels().unwrap());
    let mut dec = AtAac::new(&first.config, ch, sample).expect("decoder");
    let (mut pos, mut out) = (0, Vec::new());
    let mut buf = vec![0u8; 0xc000];
    while pos < data.len() {
        let h = adts_header(&data[pos..]).expect("ADTS frame");
        let n = dec
            .decode(&data[pos + h.header_len..pos + h.frame_len], &mut buf)
            .expect("decode");
        assert_eq!(
            n,
            1024 * (ch * sample.bytes()) as usize,
            "1024 frames per access unit"
        );
        out.extend_from_slice(&buf[..n]);
        pos += h.frame_len;
    }
    (out, ch)
}

fn snr_db(a: &[f32], b: &[f32]) -> f64 {
    let (mut s, mut n) = (0f64, 0f64);
    for (x, y) in a.iter().zip(b) {
        s += (*y as f64).powi(2);
        n += (*x as f64 - *y as f64).powi(2);
    }
    10.0 * (s / n.max(1e-30)).log10()
}

fn floats(b: &[u8]) -> Vec<f32> {
    b.as_chunks::<4>()
        .0
        .iter()
        .map(|c| f32::from_le_bytes(*c))
        .collect()
}

#[test]
fn matches_ffmpeg() {
    for name in ["aac_lc_stereo_44k", "aac_lc_mono_48k", "aac_lc_51_48k"] {
        let dir = clips();
        let (Ok(aac), Ok(want)) = (
            std::fs::read(dir.join(format!("{name}.aac"))),
            std::fs::read(dir.join(format!("{name}.f32"))),
        ) else {
            eprintln!("{name}: no clip (tests/media/make-clips.sh), skipped");
            continue;
        };
        let (got, _) = decode(&aac, None, Sample::F32);
        assert_eq!(got.len(), want.len(), "{name}: length");
        let snr = snr_db(&floats(&got), &floats(&want));
        eprintln!(
            "{name}: {} bytes, SNR {snr:.1} dB against FFmpeg",
            got.len()
        );
        assert!(snr > 60.0, "{name}: SNR {snr:.1} dB");
        let (pcm, _) = decode(&aac, None, Sample::I16);
        assert_eq!(pcm.len(), want.len() / 2, "{name}: 16-bit length");
    }
    if let Ok(aac) = std::fs::read(clips().join("aac_lc_51_48k.aac")) {
        let (stereo, ch) = decode(&aac, Some(2), Sample::F32);
        assert_eq!(ch, 2);
        assert!(
            floats(&stereo).iter().any(|v| v.abs() > 0.01),
            "downmix carries the signal"
        );
    }
}

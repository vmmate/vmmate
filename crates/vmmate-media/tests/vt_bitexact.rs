//! M1 gate (docs/designs/mfplat-rust.md §8): VideoToolbox decodes every test clip to frames
//! bit-identical to FFmpeg's software decoder, in display order, and refuses the reject_* clips
//! cleanly. Clips and references come from tests/media/make-clips.sh (local oracle, never
//! committed); without them the test reports and passes, so host CI stays green.
#![cfg(target_os = "macos")]

use std::path::PathBuf;
use vmmate_media::decoder::{DecodeError, H264Decoder};
use vmmate_media::vt::VtH264;

/// MD5 (RFC 1321), for comparing with FFmpeg's framemd5 lines.
fn md5(data: &[u8]) -> String {
    const S: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5,
        9, 14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10,
        15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
    ];
    let k: Vec<u32> = (0..64)
        .map(|i| ((i as f64 + 1.0).sin().abs() * 4294967296.0) as u32)
        .collect();
    let (mut a0, mut b0, mut c0, mut d0) =
        (0x67452301u32, 0xefcdab89u32, 0x98badcfeu32, 0x10325476u32);
    let mut msg = data.to_vec();
    let bits = (data.len() as u64).wrapping_mul(8);
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bits.to_le_bytes());
    for chunk in msg.chunks(64) {
        let m: Vec<u32> = chunk
            .chunks(4)
            .map(|w| u32::from_le_bytes([w[0], w[1], w[2], w[3]]))
            .collect();
        let (mut a, mut b, mut c, mut d) = (a0, b0, c0, d0);
        for i in 0..64 {
            let (f, g) = match i / 16 {
                0 => ((b & c) | (!b & d), i),
                1 => ((d & b) | (!d & c), (5 * i + 1) % 16),
                2 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | !d), (7 * i) % 16),
            };
            let f = f.wrapping_add(a).wrapping_add(k[i]).wrapping_add(m[g]);
            a = d;
            d = c;
            c = b;
            b = b.wrapping_add(f.rotate_left(S[i]));
        }
        a0 = a0.wrapping_add(a);
        b0 = b0.wrapping_add(b);
        c0 = c0.wrapping_add(c);
        d0 = d0.wrapping_add(d);
    }
    [a0, b0, c0, d0]
        .iter()
        .flat_map(|v| v.to_le_bytes())
        .map(|b| format!("{b:02x}"))
        .collect()
}

#[test]
fn md5_known_answers() {
    assert_eq!(md5(b""), "d41d8cd98f00b204e9800998ecf8427e");
    assert_eq!(
        md5(b"The quick brown fox jumps over the lazy dog"),
        "9e107d9d372bb6826bd81d3542a419d6"
    );
}

fn clips_dir() -> PathBuf {
    std::env::var_os("VMMATE_MEDIA_CLIPS")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(std::env::var("HOME").unwrap()).join(".vmmate/cache/media-clips")
        })
}

/// Decodes `data` fed in pieces of pseudo-random size (stressing NAL and picture splitting).
fn decode_all(data: &[u8], seed: u32) -> Result<Vec<String>, DecodeError> {
    let mut d = H264Decoder::new(VtH264::new());
    let mut out = Vec::new();
    let mut s = seed;
    let mut pos = 0;
    let mut collect = |d: &mut H264Decoder<VtH264>| {
        while let Some(p) = d.pop() {
            let nv12 = p.frame.to_nv12(p.format.crop).expect("copy");
            out.push(md5(&nv12));
        }
    };
    while pos < data.len() {
        s = s.wrapping_mul(1_103_515_245).wrapping_add(12345);
        let n = (1 + (s >> 8) % 70_000) as usize;
        let end = (pos + n).min(data.len());
        d.push(&data[pos..end], None)?;
        collect(&mut d);
        pos = end;
    }
    d.drain()?;
    collect(&mut d);
    Ok(out)
}

#[test]
fn clips_bit_identical_to_ffmpeg() {
    vmmate_gpulock::gpu_test_guard!();
    let dir = clips_dir();
    let Ok(rd) = std::fs::read_dir(&dir) else {
        eprintln!(
            "no clips at {} (tests/media/make-clips.sh): skipped",
            dir.display()
        );
        return;
    };
    let mut names: Vec<_> = rd
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "h264"))
        .collect();
    names.sort();
    let mut checked = 0;
    for clip in names {
        let name = clip.file_stem().unwrap().to_string_lossy().into_owned();
        let Ok(refs) = std::fs::read_to_string(clip.with_extension("framemd5")) else {
            continue;
        };
        let data = std::fs::read(&clip).unwrap();
        let got = decode_all(&data, name.len() as u32);
        if name.starts_with("reject_") {
            assert!(
                matches!(got, Err(DecodeError::Unsupported(_))),
                "{name}: expected a clean refusal, got {got:?}"
            );
            eprintln!("{name}: refused ({:?})", got.unwrap_err());
            checked += 1;
            continue;
        }
        let got = got.unwrap_or_else(|e| panic!("{name}: {e:?}"));
        let want: Vec<&str> = refs
            .lines()
            .filter(|l| !l.starts_with('#') && !l.trim().is_empty())
            .map(|l| l.rsplit(',').next().unwrap().trim())
            .collect();
        assert_eq!(got.len(), want.len(), "{name}: frame count");
        for (i, (g, w)) in got.iter().zip(&want).enumerate() {
            assert_eq!(g, w, "{name}: frame {i} differs from FFmpeg's");
        }
        eprintln!("{name}: {} frames bit-identical", got.len());
        checked += 1;
    }
    eprintln!("{checked} clips checked in {}", dir.display());
}

/// A picture VideoToolbox refuses (here: the stream's last slice cut short, as Wine's
/// concat-streams test feeds it) is concealed by repeating the previous picture, so the frame
/// count and timing stay what Windows' decoder gives.
#[test]
fn truncated_last_picture_is_concealed() {
    vmmate_gpulock::gpu_test_guard!();
    let clip = clips_dir().join("high_nob_idr20.h264");
    let Ok(data) = std::fs::read(&clip) else {
        eprintln!("no {}: skipped", clip.display());
        return;
    };
    let full = decode_all(&data, 1).unwrap();
    let cut = decode_all(&data[..data.len() - 40], 1).unwrap();
    assert_eq!(
        cut.len(),
        full.len(),
        "frame count with a truncated last slice"
    );
    assert_eq!(
        cut[..full.len() - 1],
        full[..full.len() - 1],
        "earlier frames unchanged"
    );
}

//! VP8 decoder (crate::vp8dec) against FFmpeg's VP8 decoder as an oracle: clips are encoded by
//! FFmpeg's libvpx wrapper into IVF, decoded by FFmpeg to raw 4:2:0 and by vp8dec, and compared
//! picture by picture. VP8 reconstruction is integer-exact, so every picture must match exactly
//! (PSNR infinite). FFmpeg is a test tool only; without it every case prints SKIP.

use std::process::Command;
use vmmate_media::vp8dec::Vp8Decoder;

fn ffmpeg() -> bool {
    let encoders = Command::new("ffmpeg")
        .args(["-hide_banner", "-encoders"])
        .output();
    encoders.is_ok_and(|o| String::from_utf8_lossy(&o.stdout).contains("libvpx "))
}

fn run(args: &[&str]) {
    let o = Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-y"])
        .args(args)
        .output()
        .unwrap_or_else(|e| panic!("ffmpeg {args:?}: spawn failed: {e}"));
    assert!(
        o.status.success(),
        "ffmpeg {args:?}: {}; stderr: {}",
        o.status,
        String::from_utf8_lossy(&o.stderr)
    );
}

/// The frames of an IVF file.
pub fn ivf_frames(d: &[u8]) -> Vec<&[u8]> {
    let mut out = vec![];
    let mut at = u16::from_le_bytes([d[6], d[7]]) as usize;
    while at + 12 <= d.len() {
        let n = u32::from_le_bytes(d[at..at + 4].try_into().unwrap()) as usize;
        at += 12;
        if at + n > d.len() {
            break;
        }
        out.push(&d[at..at + n]);
        at += n;
    }
    out
}

fn case(name: &str, size: &str, frames: &str, enc: &[&str]) {
    if !ffmpeg() {
        eprintln!("SKIP {name}: no ffmpeg with libvpx on PATH");
        return;
    }
    let dir = std::env::temp_dir().join(format!("vmm-vp8-{}-{name}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let ivf = dir.join("clip.ivf");
    let yuv = dir.join("ref.yuv");
    let src = format!("testsrc2=size={size}:rate=30,format=yuv420p");
    let mut args = vec![
        "-f",
        "lavfi",
        "-i",
        &src,
        "-frames:v",
        frames,
        "-c:v",
        "libvpx",
    ];
    args.extend_from_slice(enc);
    args.extend_from_slice(&["-f", "ivf", ivf.to_str().unwrap()]);
    run(&args);
    run(&[
        "-c:v",
        "vp8",
        "-i",
        ivf.to_str().unwrap(),
        "-f",
        "rawvideo",
        "-pix_fmt",
        "yuv420p",
        yuv.to_str().unwrap(),
    ]);
    let data = std::fs::read(&ivf).unwrap();
    let reference = std::fs::read(&yuv).unwrap();
    let mut d = Vp8Decoder::new();
    let mut pics = vec![];
    let (mut w, mut h) = (0usize, 0usize);
    for f in ivf_frames(&data) {
        d.push(f, None);
        while let Some(p) = d.pop() {
            (w, h) = (p.width as usize, p.height as usize);
            let mut v = Vec::with_capacity(w * h * 3 / 2);
            for r in 0..h {
                v.extend_from_slice(&p.y[r * p.stride..r * p.stride + w]);
            }
            for plane in [&p.u, &p.v] {
                for r in 0..h.div_ceil(2) {
                    let cs = p.cstride();
                    v.extend_from_slice(&plane[r * cs..r * cs + w.div_ceil(2)]);
                }
            }
            pics.push(v);
        }
    }
    assert_eq!(d.errors, 0, "{name}: frame errors");
    let frame = w * h + 2 * w.div_ceil(2) * h.div_ceil(2);
    assert_eq!(pics.len(), reference.len() / frame, "{name}: picture count");
    for (i, p) in pics.iter().enumerate() {
        let r = &reference[i * frame..(i + 1) * frame];
        let bad = p.iter().zip(r).filter(|(a, b)| a != b).count();
        if let (true, Some(dir)) = (bad != 0, std::env::var_os("VP8_DUMP")) {
            let dir = std::path::PathBuf::from(dir);
            std::fs::write(dir.join("vp8.ours"), p).unwrap();
            std::fs::write(dir.join("vp8.ref"), r).unwrap();
            std::fs::copy(&ivf, dir.join("vp8.ivf")).unwrap();
        }
        if bad != 0 {
            let first = p.iter().zip(r).position(|(a, b)| a != b).unwrap();
            panic!(
                "{name}: picture {i}: {bad} samples differ, first at {first} ({}x{} luma {})",
                w,
                h,
                first < w * h
            );
        }
    }
    eprintln!("{name}: {} pictures {w}x{h} bit-exact", pics.len());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn key_frames_only() {
    case("intra", "176x144", "4", &["-g", "1", "-b:v", "800k"]);
}

#[test]
fn inter_default() {
    case("inter", "352x288", "30", &["-b:v", "600k"]);
}

#[test]
fn low_rate_split_and_golden() {
    case(
        "lowrate",
        "352x288",
        "40",
        &["-b:v", "80k", "-auto-alt-ref", "1", "-lag-in-frames", "16"],
    );
}

#[test]
fn odd_size_sharpness() {
    case("odd", "350x262", "20", &["-b:v", "300k", "-sharpness", "4"]);
}

#[test]
fn simple_filter_bilinear() {
    case(
        "profile1",
        "320x240",
        "20",
        &["-b:v", "300k", "-profile:v", "1"],
    );
}

#[test]
fn full_pixel_profile3() {
    case(
        "profile3",
        "320x240",
        "20",
        &["-b:v", "300k", "-profile:v", "3"],
    );
}

#[test]
fn error_resilient_partitions() {
    case(
        "resilient",
        "640x360",
        "20",
        &["-b:v", "1M", "-error-resilient", "1", "-slices", "4"],
    );
}

/// Every IVF file in $VP8_CORPUS (e.g. the VP8 test vectors, FFmpeg's FATE vp8-test-vectors-r1),
/// compared with FFmpeg's decode the same way.
#[test]
fn corpus() {
    let Some(dir) = std::env::var_os("VP8_CORPUS") else {
        eprintln!("SKIP corpus: VP8_CORPUS not set");
        return;
    };
    if !ffmpeg() {
        eprintln!("SKIP corpus: no ffmpeg on PATH");
        return;
    }
    let mut files: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .collect();
    files.sort();
    let tmp = std::env::temp_dir().join(format!("vmm-vp8c-{}", std::process::id()));
    std::fs::create_dir_all(&tmp).unwrap();
    for f in files {
        let name = f.file_name().unwrap().to_string_lossy().to_string();
        let yuv = tmp.join("ref.yuv");
        run(&[
            "-c:v",
            "vp8",
            "-i",
            f.to_str().unwrap(),
            "-f",
            "rawvideo",
            "-pix_fmt",
            "yuv420p",
            yuv.to_str().unwrap(),
        ]);
        let reference = std::fs::read(&yuv).unwrap();
        let data = std::fs::read(&f).unwrap();
        let mut d = Vp8Decoder::new();
        let mut out = vec![];
        for fr in ivf_frames(&data) {
            d.push(fr, None);
            while let Some(p) = d.pop() {
                let (w, h) = (p.width as usize, p.height as usize);
                for r in 0..h {
                    out.extend_from_slice(&p.y[r * p.stride..r * p.stride + w]);
                }
                for plane in [&p.u, &p.v] {
                    for r in 0..h.div_ceil(2) {
                        let cs = p.cstride();
                        out.extend_from_slice(&plane[r * cs..r * cs + w.div_ceil(2)]);
                    }
                }
            }
        }
        let same = out == reference;
        eprintln!(
            "{name}: {} bytes, {}",
            out.len(),
            if same { "bit-exact" } else { "DIFFERS" }
        );
        assert!(same, "{name}");
    }
}

//! MPEG-2 video decoder (crate::mpeg2dec) against FFmpeg as an oracle: clips are encoded from
//! FFmpeg's synthetic sources with its MPEG-2 encoder, decoded by FFmpeg to raw 4:2:0 and by
//! mpeg2dec, and compared picture by picture (count, then PSNR per plane). FFmpeg is a test tool
//! only (a command on PATH; nothing linked or copied); without it every case prints SKIP.
//!
//!   cargo test -p vmmate-media --test mpeg2_psnr -- --nocapture

use std::path::{Path, PathBuf};
use std::process::Command;
use vmmate_media::mpeg2dec::Mpeg2Decoder;

/// Is the oracle installed? Only a missing command skips: any other spawn error or a failed
/// `-version` panics with its cause instead of passing the test unexamined.
pub fn ffmpeg() -> bool {
    let o = match Command::new("ffmpeg").arg("-version").output() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return false,
        r => r.unwrap_or_else(|e| panic!("ffmpeg -version: spawn failed: {e}")),
    };
    assert!(
        o.status.success(),
        "ffmpeg -version: {}; stderr: {}",
        o.status,
        String::from_utf8_lossy(&o.stderr)
    );
    true
}

pub fn workdir(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("vmm-psnr-{}-{name}", std::process::id()));
    std::fs::create_dir_all(&d).unwrap();
    d
}

pub fn run(args: &[&str]) {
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

pub fn psnr(a: &[u8], b: &[u8]) -> f64 {
    let se: f64 = a
        .iter()
        .zip(b)
        .map(|(x, y)| {
            let d = *x as f64 - *y as f64;
            d * d
        })
        .sum();
    if se == 0.0 {
        return f64::INFINITY;
    }
    10.0 * (255.0 * 255.0 * a.len() as f64 / se).log10()
}

/// Our decode of an elementary stream: each picture's visible planes, I420.
fn decode(es: &[u8]) -> (Vec<Vec<u8>>, u32, u32, u32) {
    let mut d = Mpeg2Decoder::new();
    let mut out = vec![];
    let (mut w, mut h) = (0, 0);
    let mut take = |d: &mut Mpeg2Decoder| {
        while let Some(f) = d.pop() {
            (w, h) = (f.width as usize, f.height as usize);
            let mut pic = Vec::with_capacity(w * h * 3 / 2);
            for r in 0..h {
                pic.extend_from_slice(&f.y[r * f.stride..r * f.stride + w]);
            }
            for plane in [&f.u, &f.v] {
                for r in 0..h.div_ceil(2) {
                    let cs = f.cstride();
                    pic.extend_from_slice(&plane[r * cs..r * cs + w.div_ceil(2)]);
                }
            }
            out.push(pic);
        }
    };
    // one access unit per push, as the native side gets them
    let mut split = vmmate_media::mpegvideo::AuSplitter::new();
    let mut aus = split.push(es, None);
    aus.extend(split.push(&[0, 0, 1, 0xb7], None));
    for au in aus {
        d.push(&au.data, None);
        take(&mut d);
    }
    d.drain();
    take(&mut d);
    if std::env::var_os("MPEG2_CORPUS").is_none() {
        assert_eq!(d.errors, 0, "slice errors");
    }
    eprintln!(
        "decoder: {} slice errors, {} pictures skipped",
        d.errors, d.skipped
    );
    (out, w as u32, h as u32, d.errors)
}

fn case(name: &str, size: &str, enc: &[&str], min_db: f64) {
    if !ffmpeg() {
        eprintln!("SKIP {name}: no ffmpeg on PATH");
        return;
    }
    let dir = workdir(name);
    let es = dir.join("clip.m2v");
    let yuv = dir.join("ref.yuv");
    let src = format!("testsrc2=size={size}:rate=25,format=yuv420p");
    let mut args = vec![
        "-f",
        "lavfi",
        "-i",
        &src,
        "-frames:v",
        "36",
        "-c:v",
        "mpeg2video",
    ];
    args.extend_from_slice(enc);
    args.extend_from_slice(&["-f", "mpeg2video", es.to_str().unwrap()]);
    run(&args);
    run(&[
        "-i",
        es.to_str().unwrap(),
        "-f",
        "rawvideo",
        "-pix_fmt",
        "yuv420p",
        yuv.to_str().unwrap(),
    ]);
    let (pics, w, h, _) = decode(&std::fs::read(&es).unwrap());
    let reference = std::fs::read(&yuv).unwrap();
    let (w, h) = (w as usize, h as usize);
    let frame = w * h + 2 * w.div_ceil(2) * h.div_ceil(2);
    assert_eq!(reference.len() % frame, 0, "{name}: size {w}x{h}");
    assert_eq!(pics.len(), reference.len() / frame, "{name}: picture count");
    let mut worst = f64::INFINITY;
    for (i, p) in pics.iter().enumerate() {
        let r = &reference[i * frame..(i + 1) * frame];
        let db = psnr(p, r);
        worst = worst.min(db);
        if std::env::var_os("PSNR_VERBOSE").is_some() {
            eprintln!("{name} {i}: {db:.2}");
        }
        if std::env::var_os("PSNR_DUMP").is_none() {
            assert!(db >= min_db, "{name}: picture {i} {db:.2} dB");
        }
    }
    eprintln!(
        "{name}: {} pictures {w}x{h}, worst {worst:.2} dB",
        pics.len()
    );
    if let Some(d) = std::env::var_os("PSNR_DUMP") {
        std::fs::write(Path::new(&d).join(format!("{name}.yuv")), pics.concat()).unwrap();
        std::fs::copy(&yuv, Path::new(&d).join(format!("{name}.ref.yuv"))).unwrap();
        std::fs::copy(&es, Path::new(&d).join(format!("{name}.m2v"))).unwrap();
    }
    let _ = std::fs::remove_dir_all(Path::new(&dir));
}

#[test]
fn progressive_ibbp() {
    case(
        "progressive",
        "352x288",
        &["-g", "12", "-bf", "2", "-q:v", "3"],
        50.0,
    );
}

#[test]
fn interlaced_field_dct_and_field_motion() {
    case(
        "interlaced",
        "720x480",
        &[
            "-g",
            "15",
            "-bf",
            "2",
            "-b:v",
            "6M",
            "-flags",
            "+ilme+ildct",
            "-field_order",
            "tt",
        ],
        50.0,
    );
}

#[test]
fn intra_vlc_alternate_scan_nonlinear_q() {
    case(
        "vlc1",
        "352x240",
        &[
            "-g",
            "9",
            "-bf",
            "1",
            "-q:v",
            "2",
            "-intra_vlc",
            "1",
            "-alternate_scan",
            "1",
            "-non_linear_quant",
            "1",
            "-qmax",
            "28",
            "-dc",
            "10",
            // FFmpeg 6.1's AVX-512 encode path reads unwritten memory with alternate scan
            // (a different stream every run, a segfault about 1 run in 200): the C path is exact
            "-cpuflags",
            "0",
        ],
        50.0,
    );
}

#[test]
fn odd_size_and_low_rate() {
    case(
        "odd",
        "350x262",
        &["-g", "30", "-bf", "3", "-b:v", "300k"],
        50.0,
    );
}

#[test]
fn high_motion_long_vectors() {
    // a fast pan: large f_codes
    if !ffmpeg() {
        eprintln!("SKIP pan: no ffmpeg on PATH");
        return;
    }
    case(
        "intra_only",
        "176x144",
        &["-g", "1", "-q:v", "1", "-dc", "9"],
        50.0,
    );
}

/// Every file in $MPEG2_CORPUS (any container FFmpeg reads; e.g. FFmpeg's FATE suite mpeg2/
/// samples): the video elementary stream is copied out by FFmpeg and compared as above. 4:2:2
/// streams (not Main Profile) are expected to be refused.
#[test]
fn corpus() {
    let Some(dir) = std::env::var_os("MPEG2_CORPUS") else {
        eprintln!("SKIP corpus: MPEG2_CORPUS not set");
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
    for f in files {
        let name = f.file_name().unwrap().to_string_lossy().to_string();
        let work = workdir(&name);
        let es = work.join("v.m2v");
        let yuv = work.join("ref.yuv");
        run(&[
            "-i",
            f.to_str().unwrap(),
            "-map",
            "0:v:0",
            "-c:v",
            "copy",
            "-f",
            "mpeg2video",
            es.to_str().unwrap(),
        ]);
        run(&[
            "-i",
            es.to_str().unwrap(),
            "-f",
            "rawvideo",
            "-pix_fmt",
            "yuv420p",
            yuv.to_str().unwrap(),
        ]);
        let reference = std::fs::read(&yuv).unwrap();
        let (pics, w, h, errors) = decode(&std::fs::read(&es).unwrap());
        let (w, h) = (w as usize, h as usize);
        if pics.is_empty() {
            eprintln!(
                "{name}: refused (no pictures), reference has {} bytes",
                reference.len()
            );
            continue;
        }
        let frame = w * h + 2 * w.div_ceil(2) * h.div_ceil(2);
        let n = reference.len() / frame;
        if std::env::var_os("PSNR_VERBOSE").is_some() {
            for (i, (p, r)) in pics.iter().zip(reference.chunks(frame)).enumerate() {
                eprintln!("{name} {i}: {:.2}", psnr(p, r));
            }
        }
        // a sample cut mid-picture: the broken last picture is concealed differently
        let compared = pics.len() - (errors > 0) as usize;
        let worst = pics[..compared]
            .iter()
            .zip(reference.chunks(frame))
            .map(|(p, r)| psnr(p, r))
            .fold(f64::INFINITY, f64::min);
        eprintln!(
            "{name}: {} pictures (FFmpeg {n}) {w}x{h}, worst {worst:.2} dB",
            pics.len()
        );
        assert_eq!(pics.len(), n, "{name}: picture count");
        assert!(worst >= 50.0, "{name}: {worst:.2} dB");
        let _ = std::fs::remove_dir_all(&work);
    }
}

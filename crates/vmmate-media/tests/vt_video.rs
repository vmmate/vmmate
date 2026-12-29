//! HEVC, VP9 and AV1 through VideoToolbox (`vtvideo`) on the codecs lane's generated clips:
//! every frame FFmpeg counts comes out, in display order with its sample's time, at the clip's
//! size; malformed samples never crash. AV1 decodes only where VideoToolbox has hardware for it
//! (M3+); elsewhere creating the decoder must fail cleanly. Runs under the gpu-tests lock.
#![cfg(target_os = "macos")]

use vmmate_media::h264::Stamp;
use vmmate_media::mkv;
use vmmate_media::mp4::{self, Codec, Demuxer};
use vmmate_media::vidcodec::VideoCodec;
use vmmate_media::vtvideo::{self, VtVideo};

const VP9: &[u8] = include_bytes!("data/tiny-vp9.webm");
const AV1: &[u8] = include_bytes!("data/tiny-av1.mkv");
const HEVC_MKV: &[u8] = include_bytes!("data/tiny-hevc.mkv");
const HEVC_MP4: &[u8] = include_bytes!("data/tiny-hevc.mp4");

/// (time, width, height) of every picture decoded from the file's first track.
fn decode(file: &[u8], mutate: Option<u32>) -> Result<Vec<(i64, u32, u32)>, String> {
    decode_with(file, mutate, None)
}

/// `decode` with the media type's configuration record replaced by `config`.
fn decode_with(
    file: &[u8],
    mutate: Option<u32>,
    config: Option<Vec<u8>>,
) -> Result<Vec<(i64, u32, u32)>, String> {
    let mut src = file;
    let movie = if mkv::is_matroska(&mut src) {
        mkv::parse(&mut src)
    } else {
        mp4::parse(&mut src)
    }
    .map_err(|e| format!("{e:?}"))?;
    let t = &movie.tracks[0];
    let (codec, config_of_type, size) = match &t.codec {
        Codec::Hevc { width, height, .. } => (VideoCodec::Hevc, vec![], (*width, *height)),
        Codec::Video {
            format,
            extra,
            width,
            height,
        } => match &format.to_le_bytes() {
            b"VP90" => (VideoCodec::Vp9, extra.clone(), (*width, *height)),
            b"AV01" => (VideoCodec::Av1, extra.clone(), (*width, *height)),
            f => return Err(format!("codec {f:?}")),
        },
        c => return Err(format!("codec {c:?}")),
    };
    let config = config.unwrap_or(config_of_type);
    let mut dec = VtVideo::new(codec, &config, size).map_err(|e| format!("{e:?}"))?;
    let mut d = Demuxer::new(movie);
    let mut out = vec![];
    let mut seed = mutate.unwrap_or(0);
    while let Some(mut s) = d.read(&mut src).map_err(|e| format!("{e:?}"))? {
        if s.track != 0 {
            continue;
        }
        if mutate.is_some() {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
            let at = (seed >> 8) as usize % s.data.len();
            s.data[at] ^= (seed >> 16) as u8 | 1;
        }
        let r = dec.push(
            &s.data,
            Some(Stamp {
                time: s.pts,
                duration: s.duration,
            }),
        );
        if mutate.is_none() {
            r.map_err(|e| format!("push: {e:?}"))?;
        }
        while let Some(p) = dec.pop() {
            let (w, h) = p.frame.size();
            out.push((p.time.map_or(-1, |t| t.time), w, h));
        }
    }
    dec.drain().unwrap();
    if let Some(e) = dec.last_error() {
        eprintln!("last VideoToolbox error {e}");
    }
    while let Some(p) = dec.pop() {
        let (w, h) = p.frame.size();
        out.push((p.time.map_or(-1, |t| t.time), w, h));
    }
    Ok(out)
}

fn ten_frames_in_order(got: &[(i64, u32, u32)], size: (u32, u32)) {
    let times: Vec<i64> = got.iter().map(|g| g.0).collect();
    assert_eq!(got.len(), 10, "{got:?}");
    assert!(got.iter().all(|g| (g.1, g.2) == size), "{got:?}");
    let mut sorted = times.clone();
    sorted.sort_unstable();
    assert_eq!(times, sorted, "display order");
    assert_eq!(times[1] - times[0], 1_000_000);
}

#[test]
fn hevc_in_mp4_and_matroska() {
    vmmate_gpulock::gpu_test_guard!();
    // x265 with 2 B-frames: decoding order differs from display order
    ten_frames_in_order(&decode(HEVC_MP4, None).unwrap(), (64, 48));
    ten_frames_in_order(&decode(HEVC_MKV, None).unwrap(), (64, 48));
}

#[test]
fn vp9_webm() {
    vmmate_gpulock::gpu_test_guard!();
    // 320x240: VideoToolbox's VP9 decoder does not set up for 64x48 frames
    ten_frames_in_order(&decode(VP9, None).unwrap(), (320, 240));
}

/// A Matroska VP9 CodecPrivate (feature list: profile 0, level 10, bit depth 8, chroma 1) as
/// the type's user data: 12 bytes from 0x01 like a vpcC, but not one; decoding is unaffected.
#[test]
fn vp9_with_matroska_codec_private() {
    vmmate_gpulock::gpu_test_guard!();
    let private = vec![1, 1, 0, 2, 1, 10, 3, 1, 8, 4, 1, 1];
    ten_frames_in_order(&decode_with(VP9, None, Some(private)).unwrap(), (320, 240));
}

#[test]
fn av1_by_hardware() {
    vmmate_gpulock::gpu_test_guard!();
    match decode(AV1, None) {
        Ok(got) => {
            assert!(vtvideo::hardware(VideoCodec::Av1));
            ten_frames_in_order(&got, (64, 48));
        }
        Err(e) => {
            assert!(!vtvideo::hardware(VideoCodec::Av1), "{e}");
            assert!(e.contains("Unsupported"), "{e}");
        }
    }
}

#[test]
fn corrupt_samples_never_crash() {
    vmmate_gpulock::gpu_test_guard!();
    for round in 1..40u32 {
        for f in [VP9, HEVC_MP4] {
            let _ = decode(f, Some(round));
        }
    }
}

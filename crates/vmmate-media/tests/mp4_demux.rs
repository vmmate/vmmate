//! MP4 demultiplexing against FFmpeg (local oracle, tests/media/make-clips.sh `av_h264_aac`):
//! the tracks and their sample counts, presentation times in display order, and H.264 samples
//! that decode to exactly the pictures FFmpeg's own Annex B extraction decodes to.
#![cfg(target_os = "macos")]

use std::path::PathBuf;
use vmmate_media::decoder::H264Decoder;
use vmmate_media::mp4::{self, Codec, Demuxer};
use vmmate_media::vt::VtH264;

fn clip(name: &str) -> Option<Vec<u8>> {
    let dir = std::env::var_os("VMMATE_MEDIA_CLIPS")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(std::env::var("HOME").unwrap()).join(".vmmate/cache/media-clips")
        });
    std::fs::read(dir.join(name)).ok()
}

fn pictures(stream: &[&[u8]]) -> Vec<Vec<u8>> {
    let mut d = H264Decoder::new(VtH264::new());
    let mut out = vec![];
    for piece in stream {
        d.push(piece, None).unwrap();
        while let Some(p) = d.pop() {
            out.push(p.frame.to_nv12(p.format.crop).unwrap());
        }
    }
    d.drain().unwrap();
    while let Some(p) = d.pop() {
        out.push(p.frame.to_nv12(p.format.crop).unwrap());
    }
    out
}

#[test]
fn av_clip() {
    vmmate_gpulock::gpu_test_guard!();
    let (Some(file), Some(annexb)) = (clip("av_h264_aac.mp4"), clip("av_h264_aac.video.h264"))
    else {
        eprintln!("no av_h264_aac clip (tests/media/make-clips.sh): skipped");
        return;
    };
    let mut src: &[u8] = &file;
    let movie = mp4::parse(&mut src).expect("parse");
    assert_eq!(movie.tracks.len(), 2);
    let v = movie
        .tracks
        .iter()
        .position(|t| matches!(t.codec, Codec::H264 { .. }))
        .unwrap();
    let a = movie
        .tracks
        .iter()
        .position(|t| matches!(t.codec, Codec::Aac { .. }))
        .unwrap();
    assert!(matches!(
        movie.tracks[v].codec,
        Codec::H264 {
            width: 640,
            height: 360,
            ..
        }
    ));
    assert!(matches!(
        movie.tracks[a].codec,
        Codec::Aac {
            rate: 44100,
            channels: 1,
            ..
        }
    ));
    assert_eq!(movie.tracks[v].samples.len(), 120);
    assert!(
        (39_000_000..=41_000_000).contains(&movie.duration),
        "{}",
        movie.duration
    );
    let mut dmx = Demuxer::new(movie);
    let (mut video, mut vpts, mut audio, mut last_dts) = (vec![], vec![], 0, i64::MIN);
    while let Some(s) = dmx.read(&mut src).expect("read") {
        assert!(
            s.dts >= last_dts.saturating_sub(1),
            "decoding order across tracks"
        );
        last_dts = s.dts;
        if s.track == v {
            vpts.push(s.pts);
            video.push(s.data);
        } else {
            audio += 1;
        }
    }
    assert!(audio > 150, "{audio} audio samples");
    // display order: sorted presentation times step by one frame (30 fps), from 0
    vpts.sort();
    assert_eq!(vpts[0], 0);
    assert!(
        vpts.windows(2).all(|w| (w[1] - w[0] - 333_333).abs() <= 1),
        "{vpts:?}"
    );
    let ours: Vec<&[u8]> = video.iter().map(|v| v.as_slice()).collect();
    let a = pictures(&ours);
    let b = pictures(&[&annexb]);
    assert_eq!(a.len(), 120);
    assert!(
        a == b,
        "pictures from our MP4 samples differ from FFmpeg's extraction"
    );
    // seek to 2 s: video restarts at a sync sample at or before it
    dmx.seek(20_000_000);
    let s = std::iter::from_fn(|| dmx.read(&mut src).unwrap())
        .find(|s| s.track == v)
        .unwrap();
    assert!(s.sync && s.pts <= 20_000_000, "{s:?}");
}

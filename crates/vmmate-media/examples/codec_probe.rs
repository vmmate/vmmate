//! What vmmate's media layer decodes on this Mac, measured: each format's container is
//! demultiplexed and its video decoded from a small generated clip (tests/data, FFmpeg's
//! synthetic sources), and VideoToolbox's hardware support is reported per codec. Prints one
//! JSON object per line, then a summary line.
//!
//!   scripts/with-lock.sh gpu-tests cargo run -p vmmate-media --example codec_probe
//!
//! (VideoToolbox sessions: run under the gpu-tests lock like the media tests.)

#[cfg(target_os = "macos")]
fn main() {
    use vmmate_media::decoder::H264Decoder;
    use vmmate_media::h264::Stamp;
    use vmmate_media::mkv;
    use vmmate_media::mp4::{self, Codec, Demuxer};
    use vmmate_media::vidcodec::VideoCodec;
    use vmmate_media::vt::VtH264;
    use vmmate_media::vtvideo::{self, VtVideo};

    let clips: &[(&str, &str, &[u8])] = &[
        (
            "H.264 + AAC, MP4 (fragmented)",
            "tiny-frag.mp4",
            include_bytes!("../tests/data/tiny-frag.mp4"),
        ),
        (
            "H.264 + AAC, Matroska",
            "tiny-h264.mkv",
            include_bytes!("../tests/data/tiny-h264.mkv"),
        ),
        (
            "HEVC, MP4",
            "tiny-hevc.mp4",
            include_bytes!("../tests/data/tiny-hevc.mp4"),
        ),
        (
            "HEVC, Matroska",
            "tiny-hevc.mkv",
            include_bytes!("../tests/data/tiny-hevc.mkv"),
        ),
        (
            "VP9 + Opus, WebM",
            "tiny-vp9.webm",
            include_bytes!("../tests/data/tiny-vp9.webm"),
        ),
        (
            "VP8, WebM",
            "tiny-vp8.webm",
            include_bytes!("../tests/data/tiny-vp8.webm"),
        ),
        (
            "AV1, Matroska",
            "tiny-av1.mkv",
            include_bytes!("../tests/data/tiny-av1.mkv"),
        ),
        (
            "VP8 + Vorbis, WebM",
            "tiny-vp8-vorbis.webm",
            include_bytes!("../tests/data/tiny-vp8-vorbis.webm"),
        ),
        (
            "VP9 + two Opus tracks, WebM",
            "tiny-vp9-2audio.webm",
            include_bytes!("../tests/data/tiny-vp9-2audio.webm"),
        ),
    ];
    for c in [VideoCodec::Hevc, VideoCodec::Vp9, VideoCodec::Av1] {
        println!(
            "{{\"codec\":\"{c:?}\",\"videotoolbox_hardware\":{}}}",
            vtvideo::hardware(c)
        );
    }
    let mut ok = 0;
    for (label, name, data) in clips {
        let mut src: &[u8] = data;
        let parsed = if mkv::is_matroska(&mut src) {
            mkv::parse(&mut src)
        } else {
            mp4::parse(&mut src)
        };
        let movie = match parsed {
            Ok(m) => m,
            Err(e) => {
                println!("{{\"format\":\"{label}\",\"clip\":\"{name}\",\"demux\":\"{e:?}\"}}");
                continue;
            }
        };
        let tracks: Vec<String> = movie
            .tracks
            .iter()
            .map(|t| match &t.codec {
                Codec::Video { format, .. } => {
                    String::from_utf8_lossy(&format.to_le_bytes()).into_owned()
                }
                Codec::Audio { wfx } => {
                    format!("audio 0x{:04x}", u16::from_le_bytes([wfx[0], wfx[1]]))
                }
                other => format!("{other:?}")
                    .split([' ', '{'])
                    .next()
                    .unwrap_or("?")
                    .to_string(),
            })
            .collect();
        let samples = movie.tracks[0].samples.len();
        let video = movie.tracks[0].codec.clone();
        let mut d = Demuxer::new(movie);
        let mut pictures = 0usize;
        let decoder: Result<&str, String> = match &video {
            Codec::H264 { .. } => {
                let mut dec = H264Decoder::new(VtH264::new());
                while let Ok(Some(s)) = d.read(&mut src) {
                    if s.track == 0 {
                        let _ = dec.push(&s.data, None);
                        while dec.pop().is_some() {
                            pictures += 1;
                        }
                    }
                }
                let _ = dec.drain();
                while dec.pop().is_some() {
                    pictures += 1;
                }
                Ok("VideoToolbox H.264")
            }
            // the built-in decoder (CPU; the engine uses it under VMMATE_MEDIA_GAPS=1)
            Codec::Video { format, .. } if format.to_le_bytes() == *b"VP80" => {
                let mut dec = vmmate_media::vp8dec::Vp8Decoder::new();
                while let Ok(Some(s)) = d.read(&mut src) {
                    if s.track == 0 {
                        dec.push(&s.data, None);
                        while dec.pop().is_some() {
                            pictures += 1;
                        }
                    }
                }
                Ok("built-in VP8 (VMMATE_MEDIA_GAPS)")
            }
            Codec::Hevc { .. } | Codec::Video { .. } => {
                let (codec, config, size) = match &video {
                    Codec::Hevc { width, height, .. } => {
                        (Some(VideoCodec::Hevc), vec![], (*width, *height))
                    }
                    Codec::Video {
                        format,
                        extra,
                        width,
                        height,
                    } => (
                        match &format.to_le_bytes() {
                            b"VP90" => Some(VideoCodec::Vp9),
                            b"AV01" => Some(VideoCodec::Av1),
                            _ => None,
                        },
                        extra.clone(),
                        (*width, *height),
                    ),
                    _ => unreachable!(),
                };
                match codec.map(|c| VtVideo::new(c, &config, size)) {
                    None => Err("no decoder (no VideoToolbox decoder for this codec)".into()),
                    Some(Err(e)) => Err(format!("{e:?}")),
                    Some(Ok(mut dec)) => {
                        while let Ok(Some(s)) = d.read(&mut src) {
                            if s.track == 0 {
                                let _ = dec.push(
                                    &s.data,
                                    Some(Stamp {
                                        time: s.pts,
                                        duration: s.duration,
                                    }),
                                );
                                while dec.pop().is_some() {
                                    pictures += 1;
                                }
                            }
                        }
                        let _ = dec.drain();
                        while dec.pop().is_some() {
                            pictures += 1;
                        }
                        Ok("VideoToolbox")
                    }
                }
            }
            _ => Err("first track is not video".into()),
        };
        let decodes = decoder.is_ok() && pictures == samples;
        ok += decodes as usize;
        println!(
            "{{\"format\":\"{label}\",\"clip\":\"{name}\",\"tracks\":{tracks:?},\"video_samples\":{samples},\"pictures\":{pictures},\"decoder\":{:?},\"decodes\":{decodes}}}",
            decoder.unwrap_or_else(|e| e.leak())
        );
    }
    println!(
        "{{\"summary\":\"{ok}/{} formats decode on this Mac\"}}",
        clips.len()
    );
    // MPEG-2 video (CPU; the engine uses it under VMMATE_MEDIA_GAPS=1): an
    // interlaced elementary stream (field DCT and field motion, B pictures)
    {
        use vmmate_media::mpeg2dec::Mpeg2Decoder;
        use vmmate_media::mpegvideo::AuSplitter;
        let es: &[u8] = include_bytes!("../tests/data/tiny-mpeg2.m2v");
        let mut split = AuSplitter::new();
        let mut aus = split.push(es, None);
        aus.extend(split.push(&[0, 0, 1, 0xb7], None));
        let mut dec = Mpeg2Decoder::new();
        let mut pictures = 0usize;
        for au in &aus {
            dec.push(&au.data, None);
            while dec.pop().is_some() {
                pictures += 1;
            }
        }
        dec.drain();
        while dec.pop().is_some() {
            pictures += 1;
        }
        println!(
            "{{\"format\":\"MPEG-2 video, elementary stream\",\"clip\":\"tiny-mpeg2.m2v\",\"pictures\":{pictures},\"decoder\":\"built-in MPEG-2 (VMMATE_MEDIA_GAPS)\",\"decodes\":{}}}",
            pictures == 12
        );
    }
    // Vorbis audio (pure Rust, crate::vorbis): PCM frames of every Vorbis track
    for (label, name, data) in clips {
        let mut src: &[u8] = data;
        let Ok(movie) = mkv::parse(&mut src) else {
            continue;
        };
        for t in &movie.tracks {
            let Codec::Audio { wfx } = &t.codec else {
                continue;
            };
            if u16::from_le_bytes([wfx[0], wfx[1]]) != mkv::WAVE_FORMAT_VORBIS {
                continue;
            }
            let Some(mut dec) = vmmate_media::vorbis::Vorbis::new(&wfx[18..], 2, true) else {
                println!("{{\"format\":\"{label}\",\"clip\":\"{name}\",\"vorbis\":\"refused\"}}");
                continue;
            };
            let mut out = vec![0u8; dec.max_output()];
            let mut frames = 0;
            for s in &t.samples {
                let pk = &data[s.offset as usize..][..s.size as usize];
                frames += dec.decode(pk, &mut out).map_or(0, |n| n / 8);
            }
            println!(
                "{{\"format\":\"{label}\",\"clip\":\"{name}\",\"vorbis_rate\":{},\"vorbis_frames\":{frames}}}",
                dec.rate()
            );
        }
    }
}

#[cfg(not(target_os = "macos"))]
fn main() {
    eprintln!("codec_probe: macOS only (VideoToolbox)");
}

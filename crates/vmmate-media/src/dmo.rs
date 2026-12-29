//! The native demultiplexer behind Wine's winedmo (Wine's media sources call it to split a
//! file into samples): vmmate's MP4 demultiplexer, reached through the engine's LGPL glue
//! (`engine/media/winedmo.c`, which implements winedmo's unix-call interface over these C
//! functions). Reads go back to the Windows side through the glue's `read_at`.

use crate::avi;
use crate::mp4::{self, Codec, Demuxer, Mp4Error, Sample, Source};
use std::ffi::c_void;

/// How the glue reads the file: `read_at(ctx, offset, buf, len)` returns 0 when it read exactly
/// `len` bytes.
#[repr(C)]
pub struct VmmateDemuxIo {
    pub ctx: *mut c_void,
    pub size: u64,
    pub read_at: unsafe extern "C" fn(ctx: *mut c_void, offset: u64, buf: *mut u8, len: u64) -> i32,
}

struct Io(*const VmmateDemuxIo);

impl Source for Io {
    fn size(&self) -> u64 {
        // SAFETY: the glue's io outlives the demuxer (create .. close).
        unsafe { (*self.0).size }
    }
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> bool {
        // SAFETY: as above; buf is valid for its length.
        unsafe {
            ((*self.0).read_at)((*self.0).ctx, offset, buf.as_mut_ptr(), buf.len() as u64) == 0
        }
    }
}

struct Handle {
    io: Io,
    dmx: Demuxer,
    /// A sample read but not yet delivered (the caller's buffer was too small).
    pending: Option<Sample>,
}

/// Status values of these functions.
pub const DMX_OK: i32 = 0;
pub const DMX_TOO_SMALL: i32 = 1;
pub const DMX_EOF: i32 = 2;
pub const DMX_ERROR: i32 = 3;
pub const DMX_UNSUPPORTED: i32 = 4;

/// Whether this demultiplexer handles a MIME type winedmo asks about.
///
/// # Safety
/// `mime` is null or valid for `len` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmmate_demux_supports(mime: *const u8, len: u64) -> i32 {
    if mime.is_null() || std::env::var("VMMATE_MEDIA").is_ok_and(|v| v.trim() == "0") {
        return 0;
    }
    // SAFETY: the glue's buffer of `len` bytes.
    let m = unsafe { std::slice::from_raw_parts(mime, len as usize) };
    let m = m.split(|&b| b == 0).next().unwrap_or(&[]);
    matches!(
        m,
        b"video/mp4"
            | b"audio/mp4"
            | b"video/quicktime"
            | b"audio/x-m4a"
            | b"video/x-m4v"
            | b"video/avi"
            | b"video/msvideo"
            | b"video/x-msvideo"
            | b"video/webm"
            | b"audio/webm"
            | b"video/x-matroska"
            | b"audio/x-matroska"
    ) as i32
}

/// Opens a file; null when it is not an MP4, AVI or Matroska/WebM file this demultiplexer handles.
///
/// # Safety
/// `io` stays valid until [`vmmate_demux_close`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmmate_demux_open(
    io: *const VmmateDemuxIo,
    status: *mut i32,
) -> *mut c_void {
    let set = |s| {
        if !status.is_null() {
            // SAFETY: the glue's out-pointer.
            unsafe { *status = s };
        }
    };
    if io.is_null() {
        set(DMX_ERROR);
        return std::ptr::null_mut();
    }
    let mut src = Io(io);
    let parsed = if avi::is_avi(&mut src) {
        avi::parse(&mut src)
    } else if crate::mkv::is_matroska(&mut src) {
        crate::mkv::parse(&mut src)
    } else {
        mp4::parse(&mut src)
    };
    match parsed {
        Ok(mut movie) => {
            // Opus (WebM's usual audio) decodes through vmmate's Opus MFT (mono and stereo).
            // An undecodable selected stream fails a whole Media Foundation topology, so a
            // track that decoder refuses (surround) is not offered and the video plays
            // (silently) instead of not at all. VMMATE_MEDIA_OPUS=0, or the opus class switched
            // off (VMMATE_MEDIA_OFF), withholds every Opus track; =1 offers every one (for an
            // app that brings its own decoder). The controller passes 0 whenever the
            // environment's registry lacks the Opus MFT in either view (an environment made
            // before it; crates/vmmate media.rs opus_tracks_switch).
            // Vorbis tracks the same way (vmmate's Vorbis MFT, VMMATE_MEDIA_VORBIS, class
            // "vorbis"): every Vorbis track the demultiplexer keeps is decodable (mkv checks
            // the headers; surround is downmixed).
            let env = |n: &str| std::env::var(n).ok();
            let (off, media) = (env("VMMATE_MEDIA_OFF"), env("VMMATE_MEDIA"));
            let opus = track_policy(
                "opus",
                env("VMMATE_MEDIA_OPUS").as_deref(),
                off.as_deref(),
                media.as_deref(),
            );
            let vorbis = track_policy(
                "vorbis",
                env("VMMATE_MEDIA_VORBIS").as_deref(),
                off.as_deref(),
                media.as_deref(),
            );
            let before = movie.tracks.len();
            movie.tracks.retain(|t| offered(&t.codec, opus, vorbis));
            if movie.tracks.is_empty() && before > 0 {
                set(DMX_UNSUPPORTED);
                return std::ptr::null_mut();
            }
            // Names are handed out as C strings (vmmate_demux_stream): terminated once, here,
            // so that call only reads.
            for t in &mut movie.tracks {
                if !t.name.ends_with('\0') {
                    t.name.push('\0');
                }
            }
            set(DMX_OK);
            Box::into_raw(Box::new(Handle {
                io: src,
                dmx: Demuxer::new(movie),
                pending: None,
            })) as *mut c_void
        }
        Err(e) => {
            set(match e {
                Mp4Error::Unsupported(_) => DMX_UNSUPPORTED,
                _ => DMX_ERROR,
            });
            std::ptr::null_mut()
        }
    }
}

/// # Safety
/// `h` came from [`vmmate_demux_open`]; it is not used afterwards.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmmate_demux_close(h: *mut c_void) {
    if !h.is_null() {
        // SAFETY: as documented.
        drop(unsafe { Box::from_raw(h as *mut Handle) });
    }
}

/// Stream count and duration (100 ns).
///
/// # Safety
/// `h` is live; out-pointers are writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmmate_demux_info(h: *mut c_void, streams: *mut u32, duration: *mut i64) {
    // SAFETY: as documented.
    let h = unsafe { &*(h as *const Handle) };
    // SAFETY: streams and duration are writable out-pointers (this function's contract).
    unsafe {
        *streams = h.dmx.movie.tracks.len() as u32;
        *duration = h.dmx.movie.duration;
    }
}

/// The container's MIME type, NUL-terminated (static).
///
/// # Safety
/// `h` is live.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmmate_demux_mime(h: *mut c_void) -> *const u8 {
    // SAFETY: as documented.
    let h = unsafe { &*(h as *const Handle) };
    match h.dmx.movie.mime {
        "video/avi" => c"video/avi".as_ptr() as *const u8,
        "video/webm" => c"video/webm".as_ptr() as *const u8,
        "video/x-matroska" => c"video/x-matroska".as_ptr() as *const u8,
        _ => c"video/mp4".as_ptr() as *const u8,
    }
}

/// A stream's description for the glue to turn into a media type.
#[repr(C)]
pub struct VmmateStream {
    /// 0 video; 1 AAC audio (`extra`: the AudioSpecificConfig); 2 other audio (`extra`: the
    /// complete WAVEFORMATEX, with its cbSize extra bytes).
    pub kind: u32,
    /// Video: FOURCC of the subtype ('H264'), or the D3DFORMAT number of an RGB subtype; audio:
    /// WAVE_FORMAT tag (0x1610 for AAC).
    pub format: u32,
    pub width: u32,
    pub height: u32,
    pub fps_num: u32,
    pub fps_den: u32,
    pub rate: u32,
    pub channels: u32,
    /// Audio: the AudioSpecificConfig (borrowed; valid while the handle is).
    pub extra: *const u8,
    pub extra_len: u32,
    pub language: [u8; 4],
    /// The track's name, NUL-terminated (borrowed).
    pub name: *const u8,
}

/// # Safety
/// `h` is live; `out` is writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmmate_demux_stream(
    h: *mut c_void,
    index: u32,
    out: *mut VmmateStream,
) -> i32 {
    // SAFETY: as documented.
    let h = unsafe { &*(h as *const Handle) };
    let Some(t) = h.dmx.movie.tracks.get(index as usize) else {
        return DMX_ERROR;
    };
    let mut lang = [0u8; 4];
    for (d, s) in lang.iter_mut().zip(t.language.bytes().take(3)) {
        *d = s;
    }
    // Frame rate: the most common sample duration.
    let fps = {
        let mut d: Vec<u32> = t
            .samples
            .iter()
            .map(|s| s.duration)
            .filter(|&d| d > 0)
            .take(64)
            .collect();
        d.sort_unstable();
        // reduced: 3000/100 is reported as 30/1
        d.get(d.len() / 2).map_or((0, 0), |&dur| {
            let g = gcd(t.timescale, dur);
            (t.timescale / g, dur / g)
        })
    };
    let s = match &t.codec {
        Codec::H264 {
            width,
            height,
            avcc,
            ..
        } => VmmateStream {
            kind: 0,
            format: u32::from_le_bytes(*b"H264"),
            width: *width,
            height: *height,
            fps_num: fps.0,
            fps_den: fps.1,
            rate: 0,
            channels: 0,
            // the decoder configuration after MFVIDEOFORMAT: MF_MT_USER_DATA (and, from Wine's
            // conversion, MF_MT_VIDEO_ROTATION)
            extra: avcc.as_ptr(),
            extra_len: avcc.len() as u32,
            language: lang,
            name: t.name.as_ptr(),
        },
        // HEVC as an Annex B byte stream (MFVideoFormat_HEVC), the hvcC as user data.
        Codec::Hevc {
            width,
            height,
            hvcc,
            ..
        } => VmmateStream {
            kind: 0,
            format: u32::from_le_bytes(*b"HEVC"),
            width: *width,
            height: *height,
            fps_num: fps.0,
            fps_den: fps.1,
            rate: 0,
            channels: 0,
            extra: hvcc.as_ptr(),
            extra_len: hvcc.len() as u32,
            language: lang,
            name: t.name.as_ptr(),
        },
        // Windows' MPEG-4 source names MPEG-4 Part 2 video M4S2.
        Codec::Mp4v {
            width,
            height,
            config,
        } => VmmateStream {
            kind: 0,
            format: u32::from_le_bytes(*b"M4S2"),
            width: *width,
            height: *height,
            fps_num: fps.0,
            fps_den: fps.1,
            rate: 0,
            channels: 0,
            extra: config.as_ptr(),
            extra_len: config.len() as u32,
            language: lang,
            name: t.name.as_ptr(),
        },
        Codec::Aac {
            config,
            channels,
            rate,
        } => VmmateStream {
            kind: 1,
            format: 0x1610,
            width: 0,
            height: 0,
            fps_num: 0,
            fps_den: 0,
            rate: *rate,
            channels: *channels,
            extra: config.raw.as_ptr(),
            extra_len: config.raw.len() as u32,
            language: lang,
            name: t.name.as_ptr(),
        },
        Codec::Video {
            format,
            width,
            height,
            extra,
        } => VmmateStream {
            kind: 0,
            format: *format,
            width: *width,
            height: *height,
            fps_num: fps.0,
            fps_den: fps.1,
            rate: 0,
            channels: 0,
            extra: extra.as_ptr(),
            extra_len: extra.len() as u32,
            language: lang,
            name: t.name.as_ptr(),
        },
        // the parsers build at least 18 bytes (WAVEFORMATEX)
        Codec::Audio { wfx } if wfx.len() >= 18 => VmmateStream {
            kind: 2,
            format: u16::from_le_bytes([wfx[0], wfx[1]]) as u32,
            width: 0,
            height: 0,
            fps_num: 0,
            fps_den: 0,
            rate: u32::from_le_bytes([wfx[4], wfx[5], wfx[6], wfx[7]]),
            channels: u16::from_le_bytes([wfx[2], wfx[3]]) as u32,
            extra: wfx.as_ptr(),
            extra_len: wfx.len() as u32,
            language: lang,
            name: t.name.as_ptr(),
        },
        Codec::Audio { .. } => return DMX_ERROR,
    };
    // SAFETY: as documented.
    unsafe { *out = s };
    DMX_OK
}

/// A sample's description.
#[repr(C)]
#[derive(Default)]
pub struct VmmateSample {
    pub stream: u32,
    pub sync: u32,
    pub dts: i64,
    pub pts: i64,
    pub duration: i64,
    pub size: u64,
}

/// The next sample into `dst` (`cap` bytes). DMX_TOO_SMALL keeps it for the next call and
/// reports its size.
///
/// # Safety
/// `h` is live; `dst` is valid for `cap` bytes; `out` is writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmmate_demux_read(
    h: *mut c_void,
    dst: *mut u8,
    cap: u64,
    out: *mut VmmateSample,
) -> i32 {
    // SAFETY: as documented.
    let h = unsafe { &mut *(h as *mut Handle) };
    let s = match h.pending.take() {
        Some(s) => s,
        None => match h.dmx.read(&mut h.io) {
            Ok(Some(s)) => s,
            Ok(None) => return DMX_EOF,
            Err(_) => return DMX_ERROR,
        },
    };
    let desc = VmmateSample {
        stream: s.track as u32,
        sync: s.sync as u32,
        dts: s.dts,
        pts: s.pts,
        duration: s.duration,
        size: s.data.len() as u64,
    };
    // SAFETY: as documented.
    unsafe { *out = desc };
    if (s.data.len() as u64) > cap || dst.is_null() {
        h.pending = Some(s);
        return DMX_TOO_SMALL;
    }
    // SAFETY: dst has room for the sample.
    unsafe { std::ptr::copy_nonoverlapping(s.data.as_ptr(), dst, s.data.len()) };
    DMX_OK
}

/// Positions every stream at the sync sample at or before `time` (100 ns).
///
/// # Safety
/// `h` is live.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmmate_demux_seek(h: *mut c_void, time: i64) -> i32 {
    // SAFETY: as documented.
    let h = unsafe { &mut *(h as *mut Handle) };
    h.pending = None;
    h.dmx.seek(time);
    DMX_OK
}

/// Which tracks of a codec with a vmmate decoder transform (Opus, Vorbis) the demultiplexer
/// offers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TrackPolicy {
    /// Every one (VMMATE_MEDIA_<CODEC>=1).
    All,
    /// Those vmmate's decoder takes (the default).
    Decodable,
    /// None (VMMATE_MEDIA_<CODEC>=0, or the codec's class switched off).
    None,
}

/// Whether a track is offered under the Opus and Vorbis policies.
fn offered(c: &Codec, opus: TrackPolicy, vorbis: TrackPolicy) -> bool {
    if is_opus(c) {
        opus == TrackPolicy::All || opus == TrackPolicy::Decodable && opus_decodable(c)
    } else if is_tag(c, crate::mkv::WAVE_FORMAT_VORBIS) {
        vorbis != TrackPolicy::None
    } else {
        true
    }
}

/// The policy for the class `class` from its VMMATE_MEDIA_<CODEC> value, VMMATE_MEDIA_OFF and
/// VMMATE_MEDIA (the controller's class switches, crates/vmmate/src/media.rs: with the class
/// off, no decoder is registered).
fn track_policy(
    class: &str,
    explicit: Option<&str>,
    off: Option<&str>,
    media: Option<&str>,
) -> TrackPolicy {
    match explicit.map(str::trim) {
        Some("1") => return TrackPolicy::All,
        Some("0") => return TrackPolicy::None,
        _ => {}
    }
    let class_off = media.is_some_and(|v| v.trim() == "0")
        || off.is_some_and(|o| {
            o.split(',')
                .map(|s| s.trim().to_ascii_lowercase())
                .any(|s| s == class || s == "all")
        });
    if class_off {
        TrackPolicy::None
    } else {
        TrackPolicy::Decodable
    }
}

/// An Opus track whose OpusHead (the WAVEFORMATEX's extra bytes) vmmate's decoder accepts.
fn opus_decodable(c: &Codec) -> bool {
    matches!(c, Codec::Audio { wfx } if wfx.len() > 18 && crate::opus::Head::parse(&wfx[18..]).is_some())
}

fn is_opus(c: &Codec) -> bool {
    is_tag(c, crate::mkv::WAVE_FORMAT_OPUS)
}

fn is_tag(c: &Codec, tag: u16) -> bool {
    matches!(c, Codec::Audio { wfx } if wfx.len() >= 2
        && u16::from_le_bytes([wfx[0], wfx[1]]) == tag)
}

fn gcd(mut a: u32, mut b: u32) -> u32 {
    while b != 0 {
        (a, b) = (b, a % b);
    }
    a.max(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opus_policy(o: Option<&str>, off: Option<&str>, m: Option<&str>) -> TrackPolicy {
        track_policy("opus", o, off, m)
    }

    #[test]
    fn opus_policy_switches() {
        assert_eq!(opus_policy(None, None, None), TrackPolicy::Decodable);
        assert_eq!(opus_policy(Some("1"), Some("opus"), None), TrackPolicy::All);
        assert_eq!(opus_policy(Some(" 0"), None, None), TrackPolicy::None);
        assert_eq!(
            opus_policy(None, Some("hevc, OPUS"), None),
            TrackPolicy::None
        );
        assert_eq!(opus_policy(None, Some("all"), None), TrackPolicy::None);
        assert_eq!(opus_policy(None, None, Some("0")), TrackPolicy::None);
        assert_eq!(
            opus_policy(None, Some("hevc"), Some("1")),
            TrackPolicy::Decodable
        );
    }

    /// Vorbis tracks follow their own class and variable; other codecs are always offered.
    #[test]
    fn vorbis_tracks_follow_their_switch() {
        let f: &[u8] = include_bytes!("../tests/data/tiny-vp8-vorbis.webm");
        let m = crate::mkv::parse(&mut &f[..]).unwrap();
        let vorbis = m
            .tracks
            .iter()
            .find(|t| is_tag(&t.codec, crate::mkv::WAVE_FORMAT_VORBIS))
            .unwrap();
        let other = m.tracks.iter().find(|t| !is_tag(&t.codec, 0x6771)).unwrap();
        let p = |v, off| track_policy("vorbis", v, off, None);
        let d = TrackPolicy::Decodable;
        assert!(offered(&vorbis.codec, d, p(None, None)));
        assert!(!offered(&vorbis.codec, d, p(Some("0"), None)));
        assert!(!offered(&vorbis.codec, d, p(None, Some("opus,vorbis"))));
        assert!(offered(
            &vorbis.codec,
            TrackPolicy::None,
            p(Some("1"), Some("all"))
        ));
        assert!(offered(&other.codec, TrackPolicy::None, TrackPolicy::None));
    }

    #[test]
    fn surround_opus_is_not_decodable() {
        let wfx = |channels: u8, family: u8, table: &[u8]| {
            let mut head = b"OpusHead".to_vec();
            head.extend_from_slice(&[1, channels, 0, 0, 0x80, 0xbb, 0, 0, 0, 0, family]);
            head.extend_from_slice(table);
            let mut w = vec![0x4f, 0x70];
            w.extend_from_slice(&[0; 14]);
            w.extend_from_slice(&(head.len() as u16).to_le_bytes());
            w.extend_from_slice(&head);
            Codec::Audio { wfx: w }
        };
        assert!(is_opus(&wfx(2, 0, &[])) && opus_decodable(&wfx(2, 0, &[])));
        assert!(opus_decodable(&wfx(1, 0, &[])));
        assert!(!opus_decodable(&wfx(6, 1, &[4, 2, 0, 4, 1, 2, 3, 5])));
        assert!(!opus_decodable(&Codec::Audio {
            wfx: vec![0x4f, 0x70]
        }));
    }
}

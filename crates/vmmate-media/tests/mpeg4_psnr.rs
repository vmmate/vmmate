//! MPEG-4 Part 2 through the FFmpeg subset's glue (engine/media/ffdec.c) the way the decoding
//! parser feeds it under VMMATE_MEDIA_GAPS=1: the crate's own demultiplexer output (AVI chunks,
//! MP4 samples, the BITMAPINFOHEADER tail or esds config as extradata), pushed with the stream's
//! times, popped as I420 with the times the parser gives them (AVI's decode-order times through
//! `splitter::Reorder`, MP4's from the decoder), and compared frame by frame with the ffmpeg CLI's
//! decode of the same file. Skips unless `FFDEC_GLUE` names a test build of the glue (a shared object exporting
//! `vmmate_ffdec_call`, built against any FFmpeg with the mpeg4 decoder) and ffmpeg is on PATH.
//! `MPEG4_CLIPS` (paths separated by ':') adds files beyond the bundled clips. A glue build (Linux):
//!
//!   gcc -shared -fPIC -Iengine/media engine/media/ffdec.c \
//!     $(pkg-config --cflags --libs libavcodec libswresample libavutil) -o ffdec_glue.so
#![cfg(unix)]

use std::ffi::{CString, c_char, c_int, c_void};
use std::process::Command;

use vmmate_media::abi::{Call, ffdec};
use vmmate_media::mp4::Codec;
use vmmate_media::splitter;

unsafe extern "C" {
    fn dlopen(file: *const c_char, flags: c_int) -> *mut c_void;
    fn dlsym(handle: *mut c_void, name: *const c_char) -> *mut c_void;
}

type Entry = unsafe extern "C" fn(*mut Call);

struct Glue(Entry);

impl Glue {
    fn load(path: &str) -> Glue {
        let p = CString::new(path).unwrap();
        // SAFETY: dlopen/dlsym with NUL-terminated names; RTLD_NOW is 2 on Linux and macOS.
        unsafe {
            let h = dlopen(p.as_ptr(), 2);
            assert!(!h.is_null(), "dlopen {path}");
            let f = dlsym(h, c"vmmate_ffdec_call".as_ptr());
            assert!(!f.is_null(), "no vmmate_ffdec_call in {path}");
            Glue(std::mem::transmute::<*mut c_void, Entry>(f))
        }
    }

    fn call<T>(&self, code: u32, handle: u64, params: &mut T) -> (i32, u64) {
        let mut c = Call {
            code,
            status: -1,
            handle,
            params: params as *mut T as usize as u64,
        };
        // SAFETY: the glue's one entry, with a parameter block of the code's layout.
        unsafe { (self.0)(&mut c) };
        (c.status, c.handle)
    }
}

/// A decoded picture: I420 bytes and its time.
struct Pic {
    data: Vec<u8>,
    pts: Option<i64>,
}

fn pop_all(g: &Glue, h: u64, reorder: &mut Option<splitter::Reorder>, out: &mut Vec<Pic>) {
    loop {
        let mut pk = ffdec::Peek::default();
        assert_eq!(g.call(ffdec::PEEK, h, &mut pk).0, ffdec::OK);
        if pk.available == 0 {
            return;
        }
        let (w, hh) = (pk.width as usize, pk.height as usize);
        assert!(w % 2 == 0, "odd widths are not compared");
        let mut data = vec![0u8; w * hh + 2 * (w / 2) * hh.div_ceil(2)];
        let mut p = ffdec::Pop {
            dst: data.as_mut_ptr() as usize as u64,
            dst_len: data.len() as u64,
            layout: ffdec::I420,
            pitch: w as u32,
            rows: hh as u32,
            ..Default::default()
        };
        assert_eq!(g.call(ffdec::POP, h, &mut p).0, ffdec::OK);
        let own = (pk.has_pts != 0).then_some(pk.pts);
        let pts = match reorder {
            Some(r) => {
                let t = r.next(own, pk.reorder != 0);
                r.take();
                t
            }
            None => own,
        };
        out.push(Pic { data, pts });
    }
}

/// Decodes the file's MPEG-4 Part 2 video through the glue as the decoding parser does. With
/// `nvop` = (after, bytes), that packet is inserted after packet `after` in a slot of its own,
/// as an Xvid frame drop is stored, moving the later packets one frame on.
fn decode(g: &Glue, file: &[u8], nvop: Option<(usize, &[u8])>) -> (u32, u32, Vec<Pic>) {
    let mut src = file;
    let parsed = splitter::decodebin(&mut src).expect("decoding parser");
    let s = parsed
        .streams
        .iter()
        .find(|s| s.video)
        .expect("a video stream");
    let codec = s.decode.as_ref().expect("decoded");
    let (w, h, extra): (u32, u32, &[u8]) = match codec {
        Codec::Video {
            format,
            width,
            height,
            extra,
        } => {
            assert!(splitter::is_mpeg4(*format));
            (*width, *height, extra)
        }
        Codec::Mp4v {
            width,
            height,
            config,
        } => (*width, *height, config),
        _ => panic!("not MPEG-4 Part 2"),
    };
    let mut cr = ffdec::Create {
        version: ffdec::VERSION,
        codec: ffdec::MPEG4,
        width: w,
        height: h,
        extra: extra.as_ptr() as usize as u64,
        extra_len: extra.len() as u64,
        ..Default::default()
    };
    let mut reorder = matches!(codec, Codec::Video { .. })
        .then(|| splitter::Reorder::new(splitter::decodebin_frame_duration(s)));
    let (st, handle) = g.call(ffdec::CREATE, 0, &mut cr);
    assert_eq!(st, ffdec::OK, "create");
    let mut packets: Vec<(Vec<u8>, i64, i64, bool)> = s
        .packets
        .iter()
        .map(|p| {
            let raw = file[p.offset as usize..p.offset as usize + p.size as usize].to_vec();
            let data = splitter::decoder_input(codec, raw, p.sync).unwrap();
            (data, p.start, p.stop - p.start, p.timed)
        })
        .collect();
    if let Some((after, bytes)) = nvop {
        let (start, dur) = (packets[after + 1].1, packets[after + 1].2);
        for p in &mut packets[after + 1..] {
            p.1 += dur;
        }
        packets.insert(after + 1, (bytes.to_vec(), start, dur, true));
    }
    let mut pics = vec![];
    for (data, start, dur, timed) in &packets {
        let mut push = ffdec::Push {
            data: data.as_ptr() as usize as u64,
            len: data.len() as u64,
            pts: *start,
            duration: *dur,
            has_pts: *timed as u32,
            _pad: 0,
        };
        loop {
            match g.call(ffdec::PUSH, handle, &mut push).0 {
                ffdec::E_FULL => pop_all(g, handle, &mut reorder, &mut pics),
                st => {
                    assert!(st == ffdec::OK || st == ffdec::E_DATA, "push: {st}");
                    if let Some(r) = reorder.as_mut().filter(|_| st == ffdec::OK) {
                        r.push(data.len(), *start);
                    }
                    break;
                }
            }
        }
        pop_all(g, handle, &mut reorder, &mut pics);
    }
    let mut none = 0u64;
    g.call(ffdec::DRAIN, handle, &mut none);
    pop_all(g, handle, &mut reorder, &mut pics);
    g.call(ffdec::DESTROY, handle, &mut none);
    (w, h, pics)
}

/// The ffmpeg CLI's decode: every frame as I420, in display order, none dropped or repeated.
fn reference(path: &str) -> Vec<u8> {
    let o = Command::new("ffmpeg")
        .args([
            "-v",
            "error",
            "-i",
            path,
            "-map",
            "0:v:0",
            "-fps_mode",
            "passthrough",
        ])
        .args(["-f", "rawvideo", "-pix_fmt", "yuv420p", "-"])
        .output()
        .unwrap_or_else(|e| panic!("ffmpeg {path}: spawn failed: {e}"));
    assert!(
        o.status.success(),
        "ffmpeg {path}: {}; stderr: {}",
        o.status,
        String::from_utf8_lossy(&o.stderr)
    );
    o.stdout
}

fn psnr(a: &[u8], b: &[u8]) -> f64 {
    let se: f64 = a
        .iter()
        .zip(b)
        .map(|(&x, &y)| (x as f64 - y as f64).powi(2))
        .sum();
    if se == 0.0 {
        return f64::INFINITY;
    }
    10.0 * (255.0f64.powi(2) * a.len() as f64 / se).log10()
}

#[test]
fn mpeg4_part2_matches_ffmpeg() {
    // SAFETY: the only test in this binary, so no other thread reads the environment.
    unsafe { std::env::set_var("VMMATE_MEDIA_GAPS", "1") };
    let (Some(glue), true) = (
        std::env::var_os("FFDEC_GLUE"),
        Command::new("ffmpeg").arg("-version").output().is_ok(),
    ) else {
        eprintln!("skipped: FFDEC_GLUE unset or no ffmpeg");
        return;
    };
    let g = Glue::load(glue.to_str().unwrap());
    let data = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/");
    let mut clips: Vec<String> = ["tiny-xvid.avi", "tiny-dx50-asp.avi", "tiny-mp4v.mp4"]
        .iter()
        .map(|c| format!("{data}{c}"))
        .collect();
    if let Some(more) = std::env::var_os("MPEG4_CLIPS") {
        clips.extend(more.to_str().unwrap().split(':').map(str::to_owned));
    }
    for clip in &clips {
        let file = std::fs::read(clip).unwrap();
        let (w, h, pics) = decode(&g, &file, None);
        let want = reference(clip);
        let size = (w * h + 2 * (w / 2) * h.div_ceil(2)) as usize;
        assert_eq!(want.len() % size, 0, "{clip}");
        assert_eq!(pics.len(), want.len() / size, "{clip}: frame count");
        let mut last = i64::MIN;
        let mut worst = f64::INFINITY;
        for (i, (p, r)) in pics.iter().zip(want.chunks(size)).enumerate() {
            let q = psnr(&p.data, r);
            assert!(q >= 50.0, "{clip}: frame {i} PSNR {q:.1} dB");
            worst = worst.min(q);
            let t = p
                .pts
                .unwrap_or_else(|| panic!("{clip}: frame {i} has no time"));
            assert!(t > last, "{clip}: frame {i} time {t} after {last}");
            last = t;
        }
        eprintln!(
            "{clip}: {w}x{h}, {} frames, worst PSNR {worst:.1} dB",
            pics.len()
        );
    }
    // An Xvid frame drop: a P N-VOP (vop_coded 0; 4 time-increment bits for the clip's 15 fps
    // VOL) in its own AVI slot after picture 2. The decoder takes it and shows nothing; the
    // pictures after it keep their own slots (before the reorderer resynced on the decoder's
    // times, each was stamped one frame early).
    let file = std::fs::read(format!("{data}tiny-xvid.avi")).unwrap();
    let nvop: &[u8] = &[0, 0, 1, 0xb6, 0x50, 0x9f];
    let (_, _, pics) = decode(&g, &file, Some((2, nvop)));
    let (_, _, plain) = decode(&g, &file, None);
    assert_eq!(pics.len(), plain.len(), "the N-VOP gave a picture");
    let frame = plain[1].pts.unwrap() - plain[0].pts.unwrap();
    for (i, (p, q)) in pics.iter().zip(&plain).enumerate() {
        let shift = if i > 2 { frame } else { 0 };
        assert_eq!(
            p.pts,
            q.pts.map(|t| t + shift),
            "picture {i} after the N-VOP"
        );
        assert!(p.data == q.data, "picture {i} changed");
    }
}

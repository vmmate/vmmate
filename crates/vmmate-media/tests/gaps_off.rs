//! VMMATE_MEDIA_GAPS=0 (set by this test binary before the first gaps() read; unset is the same):
//! the A5 codec paths stay off (MPEG-2 refused by the MPEG splitter,
//! VP8, WMV-in-AVI and MPEG-4 Part 2 given no decoding parser stream, the AVI splitter keeps WMV
//! and MPEG-4 Part 2 files).

use vmmate_media::splitter;

const WMV_AVI: &[u8] = include_bytes!("data/tiny-wmv2.avi");
const VP8_WEBM: &[u8] = include_bytes!("data/tiny-vp8.webm");
const M2V: &[u8] = include_bytes!("data/tiny-mpeg2.m2v");
const XVID_AVI: &[u8] = include_bytes!("data/tiny-xvid.avi");
const DX50_AVI: &[u8] = include_bytes!("data/tiny-dx50-asp.avi");
const MP4V_MP4: &[u8] = include_bytes!("data/tiny-mp4v.mp4");

fn decodebin_video(f: &[u8]) -> bool {
    let mut src = f;
    splitter::decodebin(&mut src)
        .is_ok_and(|p| p.streams.iter().any(|s| s.video && s.decode.is_some()))
}

fn avi_splitter_takes(f: &[u8]) -> bool {
    let mut src = f;
    splitter::avi(&mut src).is_ok()
}

fn mpeg_splitter_takes(f: &[u8]) -> bool {
    let mut src = f;
    splitter::mpeg(&mut src).is_ok_and(|p| p.streams.iter().any(|s| s.video))
}

fn retag_avi(base: &[u8], fourcc: &[u8; 4]) -> Vec<u8> {
    let mut out = base.to_vec();
    let mut hits = 0;
    for i in 0..out.len().saturating_sub(3) {
        if &out[i..i + 4] == b"WMV2" {
            out[i..i + 4].copy_from_slice(fourcc);
            hits += 1;
        }
    }
    assert_eq!(hits, 2);
    out
}

#[test]
fn switch_off_keeps_the_old_behaviour() {
    // SAFETY: the only test in this binary, so no other thread reads the environment.
    unsafe { std::env::set_var("VMMATE_MEDIA_GAPS", "0") };
    assert!(!vmmate_media::gaps());
    assert!(!decodebin_video(WMV_AVI));
    assert!(!decodebin_video(VP8_WEBM));
    assert!(avi_splitter_takes(WMV_AVI));
    for fourcc in [b"WMV3", b"WVC1", b"WMVA"] {
        let copy = retag_avi(WMV_AVI, fourcc);
        assert!(!decodebin_video(&copy));
        let mut src = copy.as_slice();
        let parsed = splitter::avi(&mut src).unwrap();
        let v = parsed.streams.iter().find(|s| s.video).unwrap();
        assert!(v.decode.is_none() && !v.types.is_empty() && v.types[0].temporal);
    }
    assert!(!mpeg_splitter_takes(M2V));
    for f in [XVID_AVI, DX50_AVI] {
        assert!(!decodebin_video(f));
        assert!(avi_splitter_takes(f));
    }
    assert!(!decodebin_video(MP4V_MP4));
}

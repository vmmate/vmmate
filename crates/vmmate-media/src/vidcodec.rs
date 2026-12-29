//! Bitstream pieces the VideoToolbox HEVC/VP9/AV1 decoder (`vtvideo`) needs before it can make
//! a session, platform-independent and host-tested: HEVC Annex B into NAL units and parameter
//! sets (ITU-T H.265 §7.3.1, Annex B), VP9's uncompressed frame header (VP9 bitstream
//! specification §6.2) and the VP codec configuration record built from it ('vpcC', the VP
//! codec ISO-BMFF binding §2.3), AV1's configuration record checked (av1C, AV1-ISOBMFF §2.3).
//! Written from the specifications.

/// The codecs `abi::CREATE_VIDEO` decodes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoCodec {
    Hevc,
    Vp9,
    Av1,
}

impl VideoCodec {
    pub fn from_u32(v: u32) -> Option<VideoCodec> {
        match v {
            1 => Some(VideoCodec::Hevc),
            2 => Some(VideoCodec::Vp9),
            3 => Some(VideoCodec::Av1),
            _ => None,
        }
    }
    pub fn as_u32(self) -> u32 {
        match self {
            VideoCodec::Hevc => 1,
            VideoCodec::Vp9 => 2,
            VideoCodec::Av1 => 3,
        }
    }
}

/// HEVC NAL unit types the decoder looks at.
pub const HEVC_VPS: u8 = 32;
pub const HEVC_SPS: u8 = 33;
pub const HEVC_PPS: u8 = 34;
pub const HEVC_AUD: u8 = 35;

pub fn hevc_type(nal: &[u8]) -> u8 {
    nal.first().map_or(0xff, |b| (b >> 1) & 0x3f)
}

/// The NAL units of an Annex B byte stream (start codes 00 00 01 or 00 00 00 01; trailing zero
/// bytes of a unit dropped). Bytes before the first start code are ignored.
pub fn annexb_units(d: &[u8]) -> Vec<&[u8]> {
    let mut starts = vec![];
    let mut i = 0;
    while i + 3 <= d.len() {
        if d[i] == 0 && d[i + 1] == 0 && d[i + 2] == 1 {
            starts.push(i + 3);
            i += 3;
        } else {
            i += 1;
        }
    }
    let mut out = Vec::with_capacity(starts.len());
    for (k, &s) in starts.iter().enumerate() {
        let mut e = starts.get(k + 1).map_or(d.len(), |&n| n - 3);
        while e > s && d[e - 1] == 0 {
            e -= 1;
        }
        if e > s {
            out.push(&d[s..e]);
        }
    }
    out
}

/// sps_max_num_reorder_pics of an HEVC SPS NAL unit (with its two-byte header) for the highest
/// sub-layer (H.265 §7.3.2.2): how many pictures may precede one in decoding order and follow
/// it in output order, so the depth of a display-order buffer. None when it does not parse.
pub fn hevc_reorder_depth(sps: &[u8]) -> Option<u32> {
    let rbsp = crate::bits::rbsp(sps.get(2..)?);
    let mut r = crate::bits::BitReader::new(&rbsp);
    let max_sub = sps_to_id(&mut r)?;
    r.ue().ok()?; // sps_seq_parameter_set_id
    sps_reorder(&mut r, max_sub)
}

/// The parameter set's ID (VPS: vps_video_parameter_set_id, SPS: sps_seq_parameter_set_id,
/// PPS: pps_pic_parameter_set_id), within the standard's range (16 VPS, 16 SPS, 64 PPS); None
/// for another NAL unit or one that does not parse. Sets of one kind replace by ID.
pub fn hevc_param_id(nal: &[u8]) -> Option<u32> {
    let ty = hevc_type(nal);
    if ty == HEVC_VPS {
        return Some((*nal.get(2)? >> 4) as u32);
    }
    let rbsp = crate::bits::rbsp(nal.get(2..)?);
    let mut r = crate::bits::BitReader::new(&rbsp);
    match ty {
        HEVC_SPS => {
            sps_to_id(&mut r)?;
            r.ue().ok().filter(|&id| id < 16)
        }
        HEVC_PPS => r.ue().ok().filter(|&id| id < 64),
        _ => None,
    }
}

/// Reads an SPS up to sps_seq_parameter_set_id; returns sps_max_sub_layers_minus1.
fn sps_to_id(r: &mut crate::bits::BitReader) -> Option<u32> {
    r.u(4).ok()?; // sps_video_parameter_set_id
    let max_sub = r.u(3).ok()?;
    r.u(1).ok()?; // temporal_id_nesting
    // profile_tier_level(1, max_sub): the general part, then per sub-layer flags and parts
    r.u(8).ok()?;
    r.u(32).ok()?;
    r.u(32).ok()?;
    r.u(16).ok()?;
    r.u(8).ok()?; // general_level_idc
    let mut present = vec![];
    for _ in 0..max_sub {
        present.push((r.flag().ok()?, r.flag().ok()?));
    }
    if max_sub > 0 {
        for _ in max_sub..8 {
            r.u(2).ok()?;
        }
    }
    for (profile, level) in present {
        if profile {
            r.u(32).ok()?;
            r.u(32).ok()?;
            r.u(24).ok()?;
        }
        if level {
            r.u(8).ok()?;
        }
    }
    Some(max_sub)
}

/// The rest of an SPS after its ID, to sps_max_num_reorder_pics of the highest sub-layer.
fn sps_reorder(r: &mut crate::bits::BitReader, max_sub: u32) -> Option<u32> {
    if r.ue().ok()? == 3 {
        r.u(1).ok()?; // separate_colour_plane_flag
    }
    r.ue().ok()?; // pic_width_in_luma_samples
    r.ue().ok()?;
    if r.flag().ok()? {
        for _ in 0..4 {
            r.ue().ok()?; // conformance window offsets
        }
    }
    r.ue().ok()?; // bit_depth_luma_minus8
    r.ue().ok()?;
    r.ue().ok()?; // log2_max_pic_order_cnt_lsb_minus4
    let all = r.flag().ok()?;
    let mut depth = 0;
    for _ in if all { 0 } else { max_sub }..=max_sub {
        r.ue().ok()?; // sps_max_dec_pic_buffering_minus1
        depth = r.ue().ok()?;
        r.ue().ok()?; // sps_max_latency_increase_plus1
    }
    (depth <= 16).then_some(depth)
}

/// What a VP9 frame's uncompressed header says (key frames carry the colour and size).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Vp9Header {
    pub key: bool,
    pub profile: u8,
    pub bit_depth: u8,
    /// (subsampling_x, subsampling_y)
    pub subsampling: (bool, bool),
    pub full_range: bool,
    pub color_space: u8,
    pub width: u32,
    pub height: u32,
}

struct Bits<'a> {
    d: &'a [u8],
    p: usize,
}

impl Bits<'_> {
    fn f(&mut self, n: u32) -> Option<u32> {
        let mut v = 0u32;
        for _ in 0..n {
            let b = *self.d.get(self.p / 8)?;
            v = (v << 1) | ((b >> (7 - self.p % 8)) & 1) as u32;
            self.p += 1;
        }
        Some(v)
    }
}

/// The uncompressed header of the VP9 frame at the start of `d` (the first frame of a
/// superframe); None when it is not a VP9 frame header. Non-key frames report only `key` and
/// `profile` (the rest zero).
pub fn vp9_header(d: &[u8]) -> Option<Vp9Header> {
    let mut b = Bits { d, p: 0 };
    if b.f(2)? != 2 {
        return None; // frame_marker
    }
    let low = b.f(1)?;
    let high = b.f(1)?;
    let profile = (high << 1 | low) as u8;
    if profile == 3 && b.f(1)? != 0 {
        return None;
    }
    let mut h = Vp9Header {
        key: false,
        profile,
        bit_depth: 8,
        subsampling: (true, true),
        full_range: false,
        color_space: 0,
        width: 0,
        height: 0,
    };
    if b.f(1)? == 1 {
        return Some(h); // show_existing_frame
    }
    let frame_type = b.f(1)?;
    b.f(2)?; // show_frame, error_resilient_mode
    if frame_type != 0 {
        return Some(h);
    }
    if b.f(24)? != 0x49_8342 {
        return None; // frame_sync_code
    }
    h.key = true;
    if profile >= 2 {
        h.bit_depth = if b.f(1)? == 1 { 12 } else { 10 };
    }
    h.color_space = b.f(3)? as u8;
    if h.color_space != 7 {
        h.full_range = b.f(1)? == 1;
        if profile == 1 || profile == 3 {
            h.subsampling = (b.f(1)? == 1, b.f(1)? == 1);
            b.f(1)?;
        }
    } else {
        h.full_range = true;
        h.subsampling = (false, false);
        if profile == 1 || profile == 3 {
            b.f(1)?;
        }
    }
    h.width = b.f(16)? + 1;
    h.height = b.f(16)? + 1;
    Some(h)
}

/// (colour_primaries, transfer_characteristics, matrix_coefficients) for a VP9 color_space
/// (ISO/IEC 23091-2 code points; 2 = unspecified).
pub fn vp9_colour(cs: u8) -> (u8, u8, u8) {
    match cs {
        1 | 3 => (2, 2, 6), // BT.601, SMPTE 170M
        2 => (1, 1, 1),     // BT.709
        4 => (2, 2, 7),     // SMPTE 240M
        5 => (9, 2, 9),     // BT.2020 (non-constant)
        7 => (2, 2, 0),     // sRGB (identity)
        _ => (2, 2, 2),
    }
}

/// The VP codec configuration record for a key frame's header: the full box's payload
/// (version 1, flags 0), as the 'vpcC' sample description extension carries it.
pub fn vpcc(h: &Vp9Header) -> Vec<u8> {
    let samples = h.width as u64 * h.height as u64;
    let level = [
        (36_864u64, 10u8),
        (73_728, 11),
        (122_880, 20),
        (245_760, 21),
        (552_960, 30),
        (983_040, 31),
        (2_228_224, 40),
        (8_912_896, 50),
        (35_651_584, 60),
    ]
    .iter()
    .find(|&&(n, _)| samples <= n)
    .map_or(62, |&(_, l)| l);
    // chromaSubsampling: 1 (4:2:0, colocated with luma), 2 (4:2:2), 3 (4:4:4)
    let chroma = match h.subsampling {
        (true, true) => 1,
        (true, false) => 2,
        _ => 3,
    };
    let (p, t, m) = vp9_colour(h.color_space);
    vec![
        1,
        0,
        0,
        0,
        h.profile,
        level,
        (h.bit_depth << 4) | (chroma << 1) | h.full_range as u8,
        p,
        t,
        m,
        0,
        0,
    ]
}

/// The decoder setup an AV1 configuration record (av1C) gives: (bit depth, 4:2:0, valid); the
/// record must start with marker 1 / version 1 (0x81) and hold at least its 4 fixed bytes.
pub fn av1c_ok(c: &[u8]) -> bool {
    c.len() >= 4 && c[0] == 0x81
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn annexb_split() {
        let d = [
            9, 0, 0, 0, 1, 0x40, 1, 0, 0, 1, 0x42, 2, 3, 0, 0, 0, 0, 1, 0x26, 7,
        ];
        assert_eq!(
            annexb_units(&d),
            vec![&[0x40, 1][..], &[0x42, 2, 3][..], &[0x26, 7][..]]
        );
        assert_eq!(hevc_type(&[0x40, 1]), HEVC_VPS);
        assert!(annexb_units(&[0, 0, 1]).is_empty());
    }

    #[test]
    fn hevc_sps_reorder() {
        // the SPS of tests/data/tiny-hevc.mp4 (x265, 2 B-frames): reorder depth 2
        let d = include_bytes!("../tests/data/tiny-hevc.mp4");
        let mut src: &[u8] = d;
        let m = crate::mp4::parse(&mut src).unwrap();
        let crate::mp4::Codec::Hevc { params, .. } = &m.tracks[0].codec else {
            panic!()
        };
        let sps = params.iter().find(|p| hevc_type(p) == HEVC_SPS).unwrap();
        assert_eq!(hevc_reorder_depth(sps), Some(2));
        assert_eq!(hevc_reorder_depth(&sps[..6]), None);
        assert_eq!(hevc_param_id(sps), Some(0));
        for p in params {
            assert_eq!(hevc_param_id(p), Some(0), "{p:02x?}");
        }
        // a VPS with id 3, a PPS with id 5 (ue 00110), a slice
        assert_eq!(hevc_param_id(&[0x40, 0x01, 0x3c]), Some(3));
        assert_eq!(hevc_param_id(&[0x44, 0x01, 0b0011_0100]), Some(5));
        assert_eq!(hevc_param_id(&[0x26, 0x01, 0xaf]), None);
    }

    #[test]
    fn vp9_key_frame_header() {
        // a 320x240 profile 0 key frame from tests/data/tiny-vp9.webm (libvpx), BT.601 video range
        let d = include_bytes!("../tests/data/tiny-vp9.webm");
        let at = d
            .windows(3)
            .position(|w| w == [0x49, 0x83, 0x42])
            .expect("sync code");
        let h = vp9_header(&d[at - 1..]).expect("header");
        assert!(h.key);
        assert_eq!(
            (h.profile, h.bit_depth, h.width, h.height),
            (0, 8, 320, 240)
        );
        assert_eq!(h.subsampling, (true, true));
        let c = vpcc(&h);
        assert_eq!(c.len(), 12);
        assert_eq!((c[0], c[4], c[5], c[6] >> 4), (1, 0, 20, 8));
    }

    #[test]
    fn vp9_non_key_and_garbage() {
        // frame_marker 2, profile 0, not show_existing, inter frame
        assert_eq!(vp9_header(&[0b1000_0100]).map(|h| h.key), Some(false));
        assert!(vp9_header(&[0]).is_none());
        assert!(vp9_header(&[]).is_none());
        // a key frame with a wrong sync code
        assert!(vp9_header(&[0b1000_0000, 0, 0, 0, 0, 0]).is_none());
    }
}

//! Sequence and picture parameter sets (ITU-T H.264 §7.3.2.1.1, §7.3.2.2, Annex E VUI).

use crate::bits::{BitError, BitReader, Result, rbsp};

/// The fields of a sequence parameter set this decoder needs.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Sps {
    pub profile_idc: u8,
    pub constraint_flags: u8,
    pub level_idc: u8,
    pub id: u32,
    pub chroma_format_idc: u32,
    pub separate_colour_plane: bool,
    pub bit_depth_luma: u32,
    pub bit_depth_chroma: u32,
    pub log2_max_frame_num: u32,
    pub poc_type: u32,
    pub log2_max_poc_lsb: u32,
    pub delta_pic_order_always_zero: bool,
    pub offset_for_non_ref_pic: i32,
    pub offset_for_top_to_bottom_field: i32,
    pub offset_for_ref_frame: Vec<i32>,
    pub max_num_ref_frames: u32,
    pub pic_width_in_mbs: u32,
    pub pic_height_in_map_units: u32,
    pub frame_mbs_only: bool,
    pub mb_adaptive_frame_field: bool,
    pub crop: [u32; 4], // left, right, top, bottom (in crop units)
    pub vui: Option<Vui>,
}

/// Video usability information (Annex E.1.1): the parts that set media-type attributes and the
/// output reorder depth.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Vui {
    pub sar: Option<(u32, u32)>,
    pub full_range: bool,
    /// colour_primaries, transfer_characteristics, matrix_coefficients (Table E-3..E-5).
    pub colour: Option<(u8, u8, u8)>,
    /// num_units_in_tick, time_scale.
    pub timing: Option<(u32, u32)>,
    /// max_num_reorder_frames, max_dec_frame_buffering.
    pub reorder: Option<(u32, u32)>,
}

/// Table E-1: sample aspect ratios for aspect_ratio_idc 1..=16.
const SAR: [(u32, u32); 16] = [
    (1, 1),
    (12, 11),
    (10, 11),
    (16, 11),
    (40, 33),
    (24, 11),
    (20, 11),
    (32, 11),
    (80, 33),
    (18, 11),
    (15, 11),
    (64, 33),
    (160, 99),
    (4, 3),
    (3, 2),
    (2, 1),
];

/// Profiles whose SPS carries chroma_format_idc and bit depths (§7.3.2.1.1).
fn high_profile_syntax(profile_idc: u8) -> bool {
    matches!(
        profile_idc,
        100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
    )
}

fn skip_scaling_list(r: &mut BitReader, size: usize) -> Result<()> {
    let (mut last, mut next) = (8i32, 8i32);
    for _ in 0..size {
        if next != 0 {
            let delta = r.se_range(-128, 127, "delta_scale")?;
            next = (last + delta + 256) % 256;
        }
        if next != 0 {
            last = next;
        }
    }
    Ok(())
}

fn skip_hrd(r: &mut BitReader) -> Result<()> {
    let cpb_cnt = r.ue_max(31, "cpb_cnt_minus1")? + 1;
    r.u(4)?; // bit_rate_scale
    r.u(4)?; // cpb_size_scale
    for _ in 0..cpb_cnt {
        r.ue()?; // bit_rate_value_minus1
        r.ue()?; // cpb_size_value_minus1
        r.flag()?; // cbr_flag
    }
    r.u(5)?; // initial_cpb_removal_delay_length_minus1
    r.u(5)?; // cpb_removal_delay_length_minus1
    r.u(5)?; // dpb_output_delay_length_minus1
    r.u(5)?; // time_offset_length
    Ok(())
}

fn parse_vui(r: &mut BitReader) -> Result<Vui> {
    let mut v = Vui::default();
    if r.flag()? {
        let idc = r.u(8)?;
        if idc == 255 {
            let w = r.u(16)?;
            let h = r.u(16)?;
            if w != 0 && h != 0 {
                v.sar = Some((w, h));
            }
        } else if (1..=16).contains(&idc) {
            v.sar = Some(SAR[idc as usize - 1]);
        }
    }
    if r.flag()? {
        r.flag()?; // overscan_appropriate_flag
    }
    if r.flag()? {
        r.u(3)?; // video_format
        v.full_range = r.flag()?;
        if r.flag()? {
            v.colour = Some((r.u(8)? as u8, r.u(8)? as u8, r.u(8)? as u8));
        }
    }
    if r.flag()? {
        r.ue()?; // chroma_sample_loc_type_top_field
        r.ue()?; // chroma_sample_loc_type_bottom_field
    }
    if r.flag()? {
        let tick = r.u(32)?;
        let scale = r.u(32)?;
        r.flag()?; // fixed_frame_rate_flag
        if tick != 0 && scale != 0 {
            v.timing = Some((tick, scale));
        }
    }
    let nal_hrd = r.flag()?;
    if nal_hrd {
        skip_hrd(r)?;
    }
    let vcl_hrd = r.flag()?;
    if vcl_hrd {
        skip_hrd(r)?;
    }
    if nal_hrd || vcl_hrd {
        r.flag()?; // low_delay_hrd_flag
    }
    r.flag()?; // pic_struct_present_flag
    if r.flag()? {
        r.flag()?; // motion_vectors_over_pic_boundaries_flag
        r.ue()?; // max_bytes_per_pic_denom
        r.ue()?; // max_bits_per_mb_denom
        r.ue()?; // log2_max_mv_length_horizontal
        r.ue()?; // log2_max_mv_length_vertical
        let reorder = r.ue_max(16, "max_num_reorder_frames")?;
        let dpb = r.ue_max(16, "max_dec_frame_buffering")?;
        v.reorder = Some((reorder, dpb));
    }
    Ok(v)
}

impl Sps {
    /// Parses an SPS from its NAL unit payload (after the 1-byte NAL header).
    pub fn parse(payload: &[u8]) -> Result<Sps> {
        let data = rbsp(payload);
        let mut r = BitReader::new(&data);
        let mut s = Sps {
            profile_idc: r.u(8)? as u8,
            constraint_flags: r.u(8)? as u8,
            level_idc: r.u(8)? as u8,
            id: r.ue_max(31, "seq_parameter_set_id")?,
            chroma_format_idc: 1,
            bit_depth_luma: 8,
            bit_depth_chroma: 8,
            ..Default::default()
        };
        if high_profile_syntax(s.profile_idc) {
            s.chroma_format_idc = r.ue_max(3, "chroma_format_idc")?;
            if s.chroma_format_idc == 3 {
                s.separate_colour_plane = r.flag()?;
            }
            s.bit_depth_luma = r.ue_max(6, "bit_depth_luma_minus8")? + 8;
            s.bit_depth_chroma = r.ue_max(6, "bit_depth_chroma_minus8")? + 8;
            r.flag()?; // qpprime_y_zero_transform_bypass_flag
            if r.flag()? {
                let lists = if s.chroma_format_idc != 3 { 8 } else { 12 };
                for i in 0..lists {
                    if r.flag()? {
                        skip_scaling_list(&mut r, if i < 6 { 16 } else { 64 })?;
                    }
                }
            }
        }
        s.log2_max_frame_num = r.ue_max(12, "log2_max_frame_num_minus4")? + 4;
        s.poc_type = r.ue_max(2, "pic_order_cnt_type")?;
        match s.poc_type {
            0 => s.log2_max_poc_lsb = r.ue_max(12, "log2_max_pic_order_cnt_lsb_minus4")? + 4,
            1 => {
                s.delta_pic_order_always_zero = r.flag()?;
                s.offset_for_non_ref_pic = r.se()?;
                s.offset_for_top_to_bottom_field = r.se()?;
                let n = r.ue_max(255, "num_ref_frames_in_pic_order_cnt_cycle")?;
                for _ in 0..n {
                    s.offset_for_ref_frame.push(r.se()?);
                }
            }
            _ => {}
        }
        s.max_num_ref_frames = r.ue_max(16, "max_num_ref_frames")?;
        r.flag()?; // gaps_in_frame_num_value_allowed_flag
        s.pic_width_in_mbs = r.ue_max(1023, "pic_width_in_mbs_minus1")? + 1;
        s.pic_height_in_map_units = r.ue_max(1023, "pic_height_in_map_units_minus1")? + 1;
        s.frame_mbs_only = r.flag()?;
        if !s.frame_mbs_only {
            s.mb_adaptive_frame_field = r.flag()?;
        }
        r.flag()?; // direct_8x8_inference_flag
        if r.flag()? {
            for c in s.crop.iter_mut() {
                *c = r.ue()?;
            }
        }
        if r.flag()? {
            // A VUI cut short by an encoder is tolerated: keep what parsed.
            s.vui = parse_vui(&mut r).ok();
        }
        let (w, h) = s.coded_size();
        let (cx, cy) = s.crop_units();
        let [l, rt, t, b] = s.crop.map(u64::from);
        if (l + rt) * cx as u64 >= w as u64 || (t + b) * cy as u64 >= h as u64 {
            return Err(BitError::Range("frame cropping"));
        }
        Ok(s)
    }

    /// ChromaArrayType (§7.4.2.1.1).
    pub fn chroma_array_type(&self) -> u32 {
        if self.separate_colour_plane {
            0
        } else {
            self.chroma_format_idc
        }
    }

    /// CropUnitX, CropUnitY (§7.4.2.1.1, equations 7-19..7-22).
    fn crop_units(&self) -> (u32, u32) {
        let field = 2 - self.frame_mbs_only as u32;
        match self.chroma_array_type() {
            0 => (1, field),
            1 => (2, 2 * field),
            2 => (2, field),
            _ => (1, field),
        }
    }

    /// Frame height in macroblocks (§7.4.2.1.1, equation 7-18).
    pub fn frame_height_in_mbs(&self) -> u32 {
        (2 - self.frame_mbs_only as u32) * self.pic_height_in_map_units
    }

    /// The decoded frame size before cropping (whole macroblocks).
    pub fn coded_size(&self) -> (u32, u32) {
        (self.pic_width_in_mbs * 16, self.frame_height_in_mbs() * 16)
    }

    /// The cropping rectangle: (x, y, width, height) inside the coded frame.
    pub fn crop_rect(&self) -> (u32, u32, u32, u32) {
        let (w, h) = self.coded_size();
        let (cx, cy) = self.crop_units();
        let [l, r, t, b] = self.crop;
        (cx * l, cy * t, w - cx * (l + r), h - cy * (t + b))
    }

    /// The level's MaxDpbFrames (Table A-1, equation A-1 with MaxDpbMbs), at most 16.
    pub fn max_dpb_frames(&self) -> u32 {
        // Level 1b is level_idc 11 with constraint_set3_flag in Baseline/Main/Extended, or 9.
        let mbs: u32 = match self.level_idc {
            9 | 10 => 396,
            11 if self.constraint_flags & 0x10 != 0 && matches!(self.profile_idc, 66 | 77 | 88) => {
                396
            }
            11 => 900,
            12 | 13 | 20 => 2376,
            21 => 4752,
            22 | 30 => 8100,
            31 => 18000,
            32 => 20480,
            40 | 41 => 32768,
            42 => 34816,
            50 => 110400,
            51 | 52 => 184320,
            _ => 696320, // 6, 6.1, 6.2 and anything newer
        };
        let frame_mbs = self.pic_width_in_mbs * self.frame_height_in_mbs();
        (mbs / frame_mbs.max(1)).clamp(1, 16)
    }

    /// How many decoded frames may precede a frame that is output before them: the VUI's
    /// max_num_reorder_frames when present, 0 for pic_order_cnt_type 2 (output order is
    /// decoding order) and for intra-only profiles, else the level's DPB size.
    pub fn reorder_depth(&self) -> u32 {
        if let Some(Vui {
            reorder: Some((n, _)),
            ..
        }) = &self.vui
        {
            return *n;
        }
        // Intra profiles (High 10/4:2:2/4:4:4 Intra, CAVLC 4:4:4 Intra) have no inter prediction.
        let intra =
            self.constraint_flags & 0x10 != 0 && matches!(self.profile_idc, 110 | 122 | 244 | 44);
        if self.poc_type == 2 || intra {
            0
        } else {
            self.max_dpb_frames()
        }
    }

    /// What this decoder (VideoToolbox, 8-bit 4:2:0 progressive) cannot decode, if anything.
    pub fn unsupported(&self) -> Option<&'static str> {
        if self.chroma_format_idc != 1 {
            Some("chroma format other than 4:2:0")
        } else if self.bit_depth_luma != 8 || self.bit_depth_chroma != 8 {
            Some("bit depth other than 8")
        } else if !self.frame_mbs_only {
            Some("interlaced coding (field pictures or MBAFF)")
        } else {
            None
        }
    }
}

/// The fields of a picture parameter set the slice-header parser needs.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Pps {
    pub id: u32,
    pub sps_id: u32,
    pub entropy_coding_mode: bool,
    pub bottom_field_pic_order_in_frame_present: bool,
    pub num_slice_groups: u32,
    pub num_ref_idx_l0_default: u32,
    pub num_ref_idx_l1_default: u32,
    pub weighted_pred: bool,
    pub weighted_bipred_idc: u32,
    pub redundant_pic_cnt_present: bool,
}

impl Pps {
    /// Parses a PPS from its NAL unit payload (after the NAL header). Only the fields up to
    /// redundant_pic_cnt_present_flag are read; the High-profile tail is not needed.
    pub fn parse(payload: &[u8]) -> Result<Pps> {
        let data = rbsp(payload);
        let mut r = BitReader::new(&data);
        let mut p = Pps {
            id: r.ue_max(255, "pic_parameter_set_id")?,
            sps_id: r.ue_max(31, "seq_parameter_set_id")?,
            entropy_coding_mode: r.flag()?,
            bottom_field_pic_order_in_frame_present: r.flag()?,
            num_slice_groups: r.ue_max(7, "num_slice_groups_minus1")? + 1,
            ..Default::default()
        };
        if p.num_slice_groups > 1 {
            // Flexible macroblock ordering (Baseline/Extended only): not decoded by VideoToolbox.
            return Err(BitError::Unsupported("slice groups (FMO)"));
        }
        p.num_ref_idx_l0_default = r.ue_max(31, "num_ref_idx_l0_default_active_minus1")? + 1;
        p.num_ref_idx_l1_default = r.ue_max(31, "num_ref_idx_l1_default_active_minus1")? + 1;
        p.weighted_pred = r.flag()?;
        p.weighted_bipred_idc = r.u(2)?;
        if p.weighted_bipred_idc > 2 {
            return Err(BitError::Range("weighted_bipred_idc"));
        }
        r.se()?; // pic_init_qp_minus26
        r.se()?; // pic_init_qs_minus26
        r.se()?; // chroma_qp_index_offset
        r.flag()?; // deblocking_filter_control_present_flag
        r.flag()?; // constrained_intra_pred_flag
        p.redundant_pic_cnt_present = r.flag()?;
        Ok(p)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// x264's SPS (ffmpeg 7.1.1 libx264, `-profile:v high -level 4.0 -bf 2`, 1920x1080 60 fps).
    pub const SPS_1080P: &[u8] = &[
        0x64, 0x00, 0x28, 0xac, 0xd9, 0x40, 0x78, 0x02, 0x27, 0xe5, 0xc0, 0x44, 0x00, 0x00, 0x03,
        0x00, 0x04, 0x00, 0x00, 0x03, 0x01, 0xe0, 0x3c, 0x60, 0xc6, 0x58,
    ];

    #[test]
    fn sps_1080p() {
        let s = Sps::parse(SPS_1080P).unwrap();
        assert_eq!(s.profile_idc, 100);
        assert_eq!(s.level_idc, 40);
        assert_eq!(s.coded_size(), (1920, 1088));
        assert_eq!(s.crop_rect(), (0, 0, 1920, 1080));
        assert_eq!(s.unsupported(), None);
        assert_eq!(s.poc_type, 0);
        let v = s.vui.as_ref().unwrap();
        assert_eq!(v.sar, Some((1, 1)));
        assert_eq!(v.timing, Some((1, 120))); // two ticks per frame: 60 fps
        assert_eq!(v.reorder, Some((2, 4)));
        assert_eq!(s.reorder_depth(), 2);
        assert_eq!(s.max_dpb_frames(), 4);
    }

    #[test]
    fn garbage_never_panics() {
        let mut seed = 0x1234_5678u32;
        for len in 0..64 {
            for _ in 0..200 {
                let v: Vec<u8> = (0..len)
                    .map(|_| {
                        seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
                        (seed >> 16) as u8
                    })
                    .collect();
                let _ = Sps::parse(&v);
                let _ = Pps::parse(&v);
            }
        }
    }
}

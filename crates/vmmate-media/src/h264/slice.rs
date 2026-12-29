//! Slice headers (ITU-T H.264 §7.3.3) as far as decoded reference picture marking, and picture
//! order counts (§8.2.1) for frames.

use super::ps::{Pps, Sps};
use crate::bits::{BitError, BitReader, Result, rbsp};

/// The slice header fields that identify a picture (§7.4.1.2.4) and set its order count.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SliceHeader {
    pub nal_ref_idc: u8,
    pub idr: bool,
    pub first_mb: u32,
    pub slice_type: u32, // 0..=4 (P, B, I, SP, SI)
    pub pps_id: u32,
    pub frame_num: u32,
    pub idr_pic_id: u32,
    pub poc_lsb: u32,
    pub delta_poc_bottom: i32,
    pub delta_poc: [i32; 2],
    /// memory_management_control_operation 5 (all references dropped, counts reset).
    pub mmco5: bool,
}

const P: u32 = 0;
const B: u32 = 1;
const SP: u32 = 3;

impl SliceHeader {
    /// Parses the header of a coded slice NAL unit (types 1 and 5). `payload` excludes the NAL
    /// header byte. `sps`/`pps` look parameter sets up by id.
    pub fn parse<'a>(
        nal_ref_idc: u8,
        nal_type: u8,
        payload: &[u8],
        pps: impl Fn(u32) -> Option<&'a Pps>,
        sps: impl Fn(u32) -> Option<&'a Sps>,
    ) -> Result<SliceHeader> {
        // The header is short; slices can be megabytes, so unescape only a prefix.
        let data = rbsp(&payload[..payload.len().min(1024)]);
        let mut r = BitReader::new(&data);
        let mut h = SliceHeader {
            nal_ref_idc,
            idr: nal_type == 5,
            ..Default::default()
        };
        h.first_mb = r.ue()?;
        h.slice_type = r.ue_max(9, "slice_type")? % 5;
        h.pps_id = r.ue_max(255, "pic_parameter_set_id")?;
        let p = pps(h.pps_id).ok_or(BitError::Range("slice references an unknown PPS"))?;
        let s = sps(p.sps_id).ok_or(BitError::Range("PPS references an unknown SPS"))?;
        if let Some(why) = s.unsupported() {
            return Err(BitError::Unsupported(why));
        }
        if s.separate_colour_plane {
            r.u(2)?; // colour_plane_id
        }
        h.frame_num = r.u(s.log2_max_frame_num)?;
        // frame_mbs_only_flag is 1 (unsupported() above): no field_pic_flag.
        if h.idr {
            h.idr_pic_id = r.ue_max(65535, "idr_pic_id")?;
        }
        if s.poc_type == 0 {
            h.poc_lsb = r.u(s.log2_max_poc_lsb)?;
            if p.bottom_field_pic_order_in_frame_present {
                h.delta_poc_bottom = r.se()?;
            }
        }
        if s.poc_type == 1 && !s.delta_pic_order_always_zero {
            h.delta_poc[0] = r.se()?;
            if p.bottom_field_pic_order_in_frame_present {
                h.delta_poc[1] = r.se()?;
            }
        }
        if p.redundant_pic_cnt_present {
            r.ue()?; // redundant_pic_cnt
        }
        let st = h.slice_type;
        if st == B {
            r.flag()?; // direct_spatial_mv_pred_flag
        }
        let (mut l0, mut l1) = (p.num_ref_idx_l0_default, p.num_ref_idx_l1_default);
        if (st == P || st == SP || st == B) && r.flag()? {
            l0 = r.ue_max(31, "num_ref_idx_l0_active_minus1")? + 1;
            if st == B {
                l1 = r.ue_max(31, "num_ref_idx_l1_active_minus1")? + 1;
            }
        }
        // ref_pic_list_modification (§7.3.3.1)
        let lists = match st {
            P | SP => 1,
            B => 2,
            _ => 0,
        };
        for _ in 0..lists {
            if r.flag()? {
                loop {
                    match r.ue_max(5, "modification_of_pic_nums_idc")? {
                        0..=2 => {
                            r.ue()?;
                        }
                        3 => break,
                        _ => return Err(BitError::Unsupported("MVC reference list modification")),
                    }
                }
            }
        }
        // pred_weight_table (§7.3.3.2)
        if (p.weighted_pred && (st == P || st == SP)) || (p.weighted_bipred_idc == 1 && st == B) {
            r.ue()?; // luma_log2_weight_denom
            let chroma = s.chroma_array_type() != 0;
            if chroma {
                r.ue()?; // chroma_log2_weight_denom
            }
            for n in [l0, if st == B { l1 } else { 0 }] {
                for _ in 0..n {
                    if r.flag()? {
                        r.se()?;
                        r.se()?;
                    }
                    if chroma && r.flag()? {
                        for _ in 0..4 {
                            r.se()?;
                        }
                    }
                }
            }
        }
        // dec_ref_pic_marking (§7.3.3.3)
        if nal_ref_idc != 0 {
            if h.idr {
                r.flag()?; // no_output_of_prior_pics_flag
                r.flag()?; // long_term_reference_flag
            } else if r.flag()? {
                for _ in 0..=66 {
                    let op = r.ue_max(6, "memory_management_control_operation")?;
                    match op {
                        0 => break,
                        1 | 3 => {
                            r.ue()?;
                            if op == 3 {
                                r.ue()?;
                            }
                        }
                        2 | 4 | 6 => {
                            r.ue()?;
                        }
                        _ => h.mmco5 = true,
                    }
                }
            }
        }
        Ok(h)
    }

    /// §7.4.1.2.4: does this slice start a new primary coded picture after `prev`?
    pub fn starts_new_picture(&self, prev: &SliceHeader, sps: &Sps) -> bool {
        self.frame_num != prev.frame_num
            || self.pps_id != prev.pps_id
            || (self.nal_ref_idc == 0) != (prev.nal_ref_idc == 0)
            || (sps.poc_type == 0
                && (self.poc_lsb != prev.poc_lsb || self.delta_poc_bottom != prev.delta_poc_bottom))
            || (sps.poc_type == 1 && self.delta_poc != prev.delta_poc)
            || self.idr != prev.idr
            || (self.idr && prev.idr && self.idr_pic_id != prev.idr_pic_id)
    }
}

/// Picture order count state across pictures in decoding order (§8.2.1, frames only).
#[derive(Debug, Clone, Default)]
pub struct PocState {
    prev_msb: i64,
    prev_lsb: i64,
    prev_frame_num: u32,
    prev_frame_num_offset: i64,
    prev_mmco5: bool,
}

impl PocState {
    /// The order count of the next picture in decoding order (the first slice's header).
    pub fn next(&mut self, sps: &Sps, h: &SliceHeader) -> i64 {
        let max_frame_num = 1i64 << sps.log2_max_frame_num;
        let (top, bottom) = match sps.poc_type {
            0 => {
                let max_lsb = 1i64 << sps.log2_max_poc_lsb;
                if h.idr {
                    self.prev_msb = 0;
                    self.prev_lsb = 0;
                }
                let lsb = h.poc_lsb as i64;
                let msb = if lsb < self.prev_lsb && self.prev_lsb - lsb >= max_lsb / 2 {
                    self.prev_msb.saturating_add(max_lsb)
                } else if lsb > self.prev_lsb && lsb - self.prev_lsb > max_lsb / 2 {
                    self.prev_msb.saturating_sub(max_lsb)
                } else {
                    self.prev_msb
                };
                let top = msb.saturating_add(lsb);
                let bottom = top.saturating_add(h.delta_poc_bottom as i64);
                if h.nal_ref_idc != 0 {
                    if h.mmco5 {
                        // After an mmco5 frame: prevPicOrderCntMsb 0, prevPicOrderCntLsb the
                        // frame's TopFieldOrderCnt after the reset (8.2.1: tempPicOrderCnt).
                        self.prev_msb = 0;
                        self.prev_lsb = top.saturating_sub(top.min(bottom));
                    } else {
                        self.prev_msb = msb;
                        self.prev_lsb = lsb;
                    }
                }
                (top, bottom)
            }
            _ => {
                let frame_num_offset = if h.idr {
                    0
                } else {
                    let prev_offset = if self.prev_mmco5 {
                        0
                    } else {
                        self.prev_frame_num_offset
                    };
                    if self.prev_frame_num > h.frame_num {
                        prev_offset.saturating_add(max_frame_num)
                    } else {
                        prev_offset
                    }
                };
                let fn_ = h.frame_num as i64;
                let r = if sps.poc_type == 1 {
                    let cycle = &sps.offset_for_ref_frame;
                    let mut abs = if cycle.is_empty() {
                        0
                    } else {
                        frame_num_offset.saturating_add(fn_)
                    };
                    if h.nal_ref_idc == 0 && abs > 0 {
                        abs -= 1;
                    }
                    let mut expected = 0i64;
                    if abs > 0 {
                        let n = cycle.len() as i64;
                        let delta: i64 = cycle.iter().map(|&x| x as i64).sum();
                        let (cnt, in_cycle) = ((abs - 1) / n, (abs - 1) % n);
                        expected = cnt.saturating_mul(delta);
                        for &o in &cycle[..=in_cycle as usize] {
                            expected = expected.saturating_add(o as i64);
                        }
                    }
                    if h.nal_ref_idc == 0 {
                        expected = expected.saturating_add(sps.offset_for_non_ref_pic as i64);
                    }
                    let top = expected.saturating_add(h.delta_poc[0] as i64);
                    let bottom = top
                        .saturating_add(sps.offset_for_top_to_bottom_field as i64)
                        .saturating_add(h.delta_poc[1] as i64);
                    (top, bottom)
                } else {
                    let t = if h.idr {
                        0
                    } else if h.nal_ref_idc == 0 {
                        frame_num_offset
                            .saturating_add(fn_)
                            .saturating_mul(2)
                            .saturating_sub(1)
                    } else {
                        frame_num_offset.saturating_add(fn_).saturating_mul(2)
                    };
                    (t, t)
                };
                self.prev_frame_num_offset = frame_num_offset;
                // An mmco5 picture counts as frame_num 0 for the next picture (§7.4.3).
                self.prev_frame_num = if h.mmco5 { 0 } else { h.frame_num };
                self.prev_mmco5 = h.mmco5;
                r
            }
        };
        if h.mmco5 {
            // The picture's own count after the reset: tempPicOrderCnt = Min(top, bottom) is
            // subtracted from both (§8.2.1), so the frame's count is 0.
            return 0;
        }
        top.min(bottom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sps(poc_type: u32) -> Sps {
        Sps {
            log2_max_frame_num: 4,
            poc_type,
            log2_max_poc_lsb: 5,
            frame_mbs_only: true,
            chroma_format_idc: 1,
            bit_depth_luma: 8,
            bit_depth_chroma: 8,
            offset_for_ref_frame: vec![2],
            offset_for_non_ref_pic: -1,
            ..Default::default()
        }
    }

    fn hdr(idr: bool, ref_idc: u8, frame_num: u32, lsb: u32) -> SliceHeader {
        SliceHeader {
            idr,
            nal_ref_idc: ref_idc,
            frame_num,
            poc_lsb: lsb,
            ..Default::default()
        }
    }

    #[test]
    fn poc_type0_wraps() {
        let s = sps(0); // MaxPicOrderCntLsb 32
        let mut st = PocState::default();
        assert_eq!(st.next(&s, &hdr(true, 1, 0, 0)), 0);
        assert_eq!(st.next(&s, &hdr(false, 1, 1, 8)), 8);
        assert_eq!(st.next(&s, &hdr(false, 0, 2, 4)), 4);
        assert_eq!(st.next(&s, &hdr(false, 1, 2, 24)), 24);
        assert_eq!(st.next(&s, &hdr(false, 1, 3, 2)), 34); // wrapped: msb 32
        assert_eq!(st.next(&s, &hdr(true, 1, 0, 0)), 0);
    }

    #[test]
    fn poc_type2_follows_frame_num() {
        let s = sps(2); // MaxFrameNum 16
        let mut st = PocState::default();
        assert_eq!(st.next(&s, &hdr(true, 1, 0, 0)), 0);
        assert_eq!(st.next(&s, &hdr(false, 1, 1, 0)), 2);
        assert_eq!(st.next(&s, &hdr(false, 0, 2, 0)), 3);
        let mut last = 3;
        for i in 2..40u32 {
            let p = st.next(&s, &hdr(false, 1, i % 16, 0));
            assert!(p > last, "frame_num wrap keeps counts increasing");
            last = p;
        }
    }

    #[test]
    fn poc_type1_cycle() {
        let s = sps(1); // one ref frame per cycle, offset 2; non-ref offset -1
        let mut st = PocState::default();
        assert_eq!(st.next(&s, &hdr(true, 1, 0, 0)), 0);
        assert_eq!(st.next(&s, &hdr(false, 1, 1, 0)), 2);
        // non-reference: absFrameNum 2 - 1 = 1 -> expected 2, plus offset_for_non_ref_pic -1
        assert_eq!(st.next(&s, &hdr(false, 0, 2, 0)), 1);
        assert_eq!(st.next(&s, &hdr(false, 1, 2, 0)), 4);
    }
}

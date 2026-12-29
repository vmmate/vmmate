//! Our own VP8 decoder (RFC 6386, "VP8 Data Format and Decoding Guide"): the boolean entropy
//! decoder (7), frame header (9, 19.2), segmentation and loop-filter adjustments (9.3, 9.6),
//! macroblock modes and motion vectors (11, 16, 17), DCT/WHT token decoding (13), dequantisation
//! (14.1), inverse transforms (14.3, 14.4), intra prediction (12), six-tap and bilinear inter
//! prediction (18) and the normal and simple loop filters (15). Written from the RFC's prose and
//! tables (tables.rs is the RFC's data). All
//! arithmetic is integer, as the RFC specifies it, so output is bit-exact with any conforming
//! decoder. Portable Rust, host-tested against FFmpeg's decoder as an oracle.
//!
//! Input is untrusted: the boolean decoder reads zeros past the end of a partition, partition
//! sizes are checked against the frame, frame sizes are capped at MAX_SIDE, every table index is
//! bounded by construction, and inter prediction replicates the reference's edges for vectors
//! that point outside it.
#![allow(
    clippy::needless_range_loop,
    reason = "the RFC indexes several parallel tables by position"
)]

pub mod tables;

use crate::mpeg2dec::Frame;
use std::collections::VecDeque;
use std::sync::Arc;
use tables::*;

/// Largest frame side accepted.
pub const MAX_SIDE: u32 = 4096;
/// Pictures kept ready before the oldest is dropped.
pub const MAX_QUEUED: usize = 16;
const POOL: usize = 6;

const ZIGZAG: [usize; 16] = [0, 1, 4, 8, 5, 2, 3, 6, 9, 12, 13, 10, 7, 11, 14, 15];

// macroblock-level luma modes
const DC_PRED: u8 = 0;
const V_PRED: u8 = 1;
const H_PRED: u8 = 2;
const TM_PRED: u8 = 3;
const B_PRED: u8 = 4;
const NEAREST: u8 = 5;
const NEAR: u8 = 6;
const ZERO: u8 = 7;
const NEW: u8 = 8;
const SPLIT: u8 = 9;

// subblock intra modes (RFC order)
const B_DC: u8 = 0;
const B_TM: u8 = 1;
const B_VE: u8 = 2;
const B_HE: u8 = 3;
const B_LD: u8 = 4;
const B_RD: u8 = 5;
const B_VR: u8 = 6;
const B_VL: u8 = 7;
const B_HD: u8 = 8;
const B_HU: u8 = 9;

const KF_YMODE_TREE: [i8; 8] = [
    -(B_PRED as i8),
    2,
    4,
    6,
    -(DC_PRED as i8),
    -(V_PRED as i8),
    -(H_PRED as i8),
    -(TM_PRED as i8),
];
const YMODE_TREE: [i8; 8] = [
    -(DC_PRED as i8),
    2,
    4,
    6,
    -(V_PRED as i8),
    -(H_PRED as i8),
    -(TM_PRED as i8),
    -(B_PRED as i8),
];
const UV_MODE_TREE: [i8; 6] = [
    -(DC_PRED as i8),
    2,
    -(V_PRED as i8),
    4,
    -(H_PRED as i8),
    -(TM_PRED as i8),
];
const BMODE_TREE: [i8; 18] = [
    -(B_DC as i8),
    2,
    -(B_TM as i8),
    4,
    -(B_VE as i8),
    6,
    8,
    12,
    -(B_HE as i8),
    10,
    -(B_RD as i8),
    -(B_VR as i8),
    -(B_LD as i8),
    14,
    -(B_VL as i8),
    16,
    -(B_HD as i8),
    -(B_HU as i8),
];
const SMALL_MV_TREE: [i8; 14] = [2, 8, 4, 6, -0, -1, -2, -3, 10, 12, -4, -5, -6, -7];
const MV_PARTITION_TREE: [i8; 6] = [-3, 2, -2, 4, -0, -1];
const SUB_MV_REF_TREE: [i8; 6] = [-0, 2, -1, 4, -2, -3];

/// Subblock to partition, per split type (0 top/bottom, 1 left/right, 2 quarters, 3 sixteen).
const MB_SPLITS: [[u8; 16]; 4] = [
    [0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 1, 1, 1, 1],
    [0, 0, 1, 1, 0, 0, 1, 1, 0, 0, 1, 1, 0, 0, 1, 1],
    [0, 0, 1, 1, 0, 0, 1, 1, 2, 2, 3, 3, 2, 2, 3, 3],
    [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15],
];
const MB_SPLIT_COUNT: [usize; 4] = [2, 2, 4, 16];

/// The boolean entropy decoder (RFC 6386 section 7).
struct Bool<'a> {
    d: &'a [u8],
    pos: usize,
    value: u32,
    range: u32,
    bits: u32,
}

impl<'a> Bool<'a> {
    fn new(d: &'a [u8]) -> Self {
        let b = |i: usize| d.get(i).copied().unwrap_or(0) as u32;
        Bool {
            d,
            pos: 2,
            value: b(0) << 8 | b(1),
            range: 255,
            bits: 0,
        }
    }
    #[inline]
    fn read(&mut self, prob: u8) -> bool {
        let split = 1 + (((self.range - 1) * prob as u32) >> 8);
        let big = split << 8;
        let r = if self.value >= big {
            self.range -= split;
            self.value -= big;
            true
        } else {
            self.range = split;
            false
        };
        while self.range < 128 {
            self.value <<= 1;
            self.range <<= 1;
            self.bits += 1;
            if self.bits == 8 {
                self.bits = 0;
                self.value |= self.d.get(self.pos).copied().unwrap_or(0) as u32;
                self.pos += 1;
            }
        }
        r
    }
    fn lit(&mut self, n: u32) -> u32 {
        (0..n).fold(0, |v, _| v << 1 | self.read(128) as u32)
    }
    /// A magnitude of n bits, then its sign.
    fn signed(&mut self, n: u32) -> i32 {
        let v = self.lit(n) as i32;
        if self.read(128) { -v } else { v }
    }
    /// An optional signed field: a flag, then the value.
    fn opt_signed(&mut self, n: u32) -> i32 {
        if self.read(128) { self.signed(n) } else { 0 }
    }
    fn tree(&mut self, t: &[i8], p: &[u8]) -> u8 {
        let mut i = 0usize;
        loop {
            let n = t[i + self.read(p[i >> 1]) as usize];
            if n <= 0 {
                return (-n) as u8;
            }
            i = n as usize;
        }
    }
    /// Past the partition's end by more than the decoder's look-ahead.
    fn exhausted(&self) -> bool {
        self.pos > self.d.len() + 2
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct Mv {
    row: i16,
    col: i16,
}

#[derive(Clone, Copy)]
struct MbInfo {
    y: u8,
    uv: u8,
    /// 0 intra, 1 last, 2 golden, 3 alternate.
    rf: u8,
    mv: Mv,
    bmodes: [u8; 16],
    mvs: [Mv; 16],
    segment: u8,
    skip: bool,
}

impl Default for MbInfo {
    fn default() -> Self {
        MbInfo {
            y: DC_PRED,
            uv: DC_PRED,
            rf: 0,
            mv: Mv::default(),
            bmodes: [B_DC; 16],
            mvs: [Mv::default(); 16],
            segment: 0,
            skip: false,
        }
    }
}

/// What persists from frame to frame.
#[derive(Clone)]
struct Probs {
    coeff: [[[[u8; 11]; 3]; 8]; 4],
    mv: [[u8; 19]; 2],
    ymode: [u8; 4],
    uvmode: [u8; 3],
}

impl Default for Probs {
    fn default() -> Self {
        Probs {
            coeff: DEFAULT_COEFF_PROBS,
            mv: DEFAULT_MV_CONTEXT,
            ymode: YMODE_PROB,
            uvmode: UV_MODE_PROB,
        }
    }
}

#[derive(Clone, Copy, Default)]
struct Quant {
    y1: [i32; 2],
    y2: [i32; 2],
    uv: [i32; 2],
}

/// A VP8 decoder: one compressed frame per push.
pub struct Vp8Decoder {
    width: u32,
    height: u32,
    mbw: usize,
    mbh: usize,
    probs: Probs,
    seg_enabled: bool,
    seg_abs: bool,
    seg_q: [i32; 4],
    seg_lf: [i32; 4],
    seg_probs: [u8; 3],
    seg_map: Vec<u8>,
    lf_delta: bool,
    ref_lf: [i32; 4],
    mode_lf: [i32; 4],
    sign_bias: [bool; 4],
    last: Option<Arc<Frame>>,
    golden: Option<Arc<Frame>>,
    alt: Option<Arc<Frame>>,
    out: VecDeque<Arc<Frame>>,
    pool: Vec<Arc<Frame>>,
    /// Frames refused (bad header, missing reference) or with a truncated partition.
    pub errors: u32,
}

impl Default for Vp8Decoder {
    fn default() -> Self {
        Self::new()
    }
}

/// Per-frame header values the macroblock loop needs.
struct Hdr {
    key: bool,
    version: u8,
    simple_lf: bool,
    lf_level: i32,
    sharpness: i32,
    quant: [Quant; 4],
    skip_prob: Option<u8>,
    prob_intra: u8,
    prob_last: u8,
    prob_gf: u8,
    update_map: bool,
}

impl Vp8Decoder {
    pub fn new() -> Vp8Decoder {
        Vp8Decoder {
            width: 0,
            height: 0,
            mbw: 0,
            mbh: 0,
            probs: Probs::default(),
            seg_enabled: false,
            seg_abs: false,
            seg_q: [0; 4],
            seg_lf: [0; 4],
            seg_probs: [255; 3],
            seg_map: vec![],
            lf_delta: false,
            ref_lf: [0; 4],
            mode_lf: [0; 4],
            sign_bias: [false; 4],
            last: None,
            golden: None,
            alt: None,
            out: VecDeque::new(),
            pool: vec![],
            errors: 0,
        }
    }

    pub fn queued(&self) -> usize {
        self.out.len()
    }
    pub fn peek(&self) -> Option<&Arc<Frame>> {
        self.out.front()
    }
    pub fn pop(&mut self) -> Option<Arc<Frame>> {
        self.out.pop_front()
    }
    /// Drops queued pictures and references (a seek: decoding resumes at the next key frame).
    pub fn flush(&mut self) {
        self.out.clear();
        self.last = None;
        self.golden = None;
        self.alt = None;
    }

    /// Decodes one frame; a frame shown (show_frame) is queued with time.
    pub fn push(&mut self, data: &[u8], time: Option<(i64, i64)>) {
        let saved = (
            self.probs.clone(),
            self.seg_enabled,
            self.seg_abs,
            self.seg_q,
            self.seg_lf,
            self.seg_probs,
            self.lf_delta,
            self.ref_lf,
            self.mode_lf,
            self.sign_bias,
        );
        match self.decode(data, time) {
            Ok(false) => {}
            // decoded with a truncated partition: shown, its header updates kept
            Ok(true) => self.errors += 1,
            // a refused header leaves the persistent entropy and segment state as it was
            Err(()) => {
                self.errors += 1;
                (
                    self.probs,
                    self.seg_enabled,
                    self.seg_abs,
                    self.seg_q,
                    self.seg_lf,
                    self.seg_probs,
                    self.lf_delta,
                    self.ref_lf,
                    self.mode_lf,
                    self.sign_bias,
                ) = saved;
            }
        }
    }

    fn frame(&mut self) -> Frame {
        let (stride, rows) = (self.mbw * 16, self.mbh * 16);
        if let Some(i) = self
            .pool
            .iter()
            .position(|f| Arc::strong_count(f) == 1 && f.stride == stride && f.rows == rows)
        {
            let a = self.pool.swap_remove(i);
            if let Ok(f) = Arc::try_unwrap(a) {
                return f;
            }
        }
        Frame::new(stride, rows)
    }

    /// Ok(true): decoded, a partition was truncated.
    fn decode(&mut self, data: &[u8], time: Option<(i64, i64)>) -> Result<bool, ()> {
        if data.len() < 3 {
            return Err(());
        }
        let tag = data[0] as u32 | (data[1] as u32) << 8 | (data[2] as u32) << 16;
        let key = tag & 1 == 0;
        let version = ((tag >> 1) & 7) as u8;
        let show = (tag >> 4) & 1 == 1;
        let first_size = (tag >> 5) as usize;
        let mut at = 3usize;
        if key {
            let h = data.get(3..10).ok_or(())?;
            if h[..3] != [0x9d, 0x01, 0x2a] {
                return Err(());
            }
            let w = (h[3] as u32 | (h[4] as u32) << 8) & 0x3fff;
            let ht = (h[5] as u32 | (h[6] as u32) << 8) & 0x3fff;
            if w == 0 || ht == 0 || w > MAX_SIDE || ht > MAX_SIDE {
                return Err(());
            }
            if w != self.width || ht != self.height {
                self.width = w;
                self.height = ht;
                self.mbw = w.div_ceil(16) as usize;
                self.mbh = ht.div_ceil(16) as usize;
                self.seg_map = vec![0; self.mbw * self.mbh];
                self.pool.clear();
                // the old size's references go even if this frame then fails to decode
                self.last = None;
                self.golden = None;
                self.alt = None;
            }
            at = 10;
            self.probs = Probs::default();
            self.seg_enabled = false;
            self.seg_abs = false;
            self.seg_q = [0; 4];
            self.seg_lf = [0; 4];
            self.lf_delta = false;
            self.ref_lf = [0; 4];
            self.mode_lf = [0; 4];
            self.sign_bias = [false; 4];
        } else if self.last.is_none() || self.golden.is_none() || self.alt.is_none() {
            return Err(());
        }
        let first = data
            .get(at..at.checked_add(first_size).ok_or(())?)
            .ok_or(())?;
        let mut b = Bool::new(first);
        if key {
            b.lit(2); // colour space, clamping type
        }
        self.seg_enabled = b.read(128);
        let mut update_map = false;
        if self.seg_enabled {
            update_map = b.read(128);
            if b.read(128) {
                self.seg_abs = b.read(128);
                for q in &mut self.seg_q {
                    *q = b.opt_signed(7);
                }
                for l in &mut self.seg_lf {
                    *l = b.opt_signed(6);
                }
            }
            if update_map {
                for p in &mut self.seg_probs {
                    *p = if b.read(128) { b.lit(8) as u8 } else { 255 };
                }
            }
        }
        let simple_lf = b.read(128);
        let lf_level = b.lit(6) as i32;
        let sharpness = b.lit(3) as i32;
        self.lf_delta = b.read(128);
        if self.lf_delta && b.read(128) {
            for d in self.ref_lf.iter_mut().chain(self.mode_lf.iter_mut()) {
                if b.read(128) {
                    *d = b.signed(6);
                }
            }
        }
        let parts = 1usize << b.lit(2);
        let q_index = b.lit(7) as i32;
        let deltas: [i32; 5] = std::array::from_fn(|_| b.opt_signed(4));
        let mut refresh = (true, true, true);
        let (mut copy_gf, mut copy_arf) = (0, 0);
        if !key {
            refresh.0 = b.read(128);
            refresh.1 = b.read(128);
            if !refresh.0 {
                copy_gf = b.lit(2);
            }
            if !refresh.1 {
                copy_arf = b.lit(2);
            }
            self.sign_bias[2] = b.read(128);
            self.sign_bias[3] = b.read(128);
        }
        let refresh_probs = b.read(128);
        if !key {
            refresh.2 = b.read(128);
        }
        let saved = (!refresh_probs).then(|| self.probs.clone());
        for i in 0..4 {
            for j in 0..8 {
                for k in 0..3 {
                    for l in 0..11 {
                        if b.read(COEFF_UPDATE_PROBS[i][j][k][l]) {
                            self.probs.coeff[i][j][k][l] = b.lit(8) as u8;
                        }
                    }
                }
            }
        }
        let skip_prob = b.read(128).then(|| b.lit(8) as u8);
        let (mut prob_intra, mut prob_last, mut prob_gf) = (0, 0, 0);
        if !key {
            prob_intra = b.lit(8) as u8;
            prob_last = b.lit(8) as u8;
            prob_gf = b.lit(8) as u8;
            if b.read(128) {
                for p in &mut self.probs.ymode {
                    *p = b.lit(8) as u8;
                }
            }
            if b.read(128) {
                for p in &mut self.probs.uvmode {
                    *p = b.lit(8) as u8;
                }
            }
            for i in 0..2 {
                for j in 0..19 {
                    if b.read(MV_UPDATE_PROBS[i][j]) {
                        let x = b.lit(7) as u8;
                        self.probs.mv[i][j] = if x != 0 { x << 1 } else { 1 };
                    }
                }
            }
        }
        // the token partitions
        let mut rest = &data[at + first_size..];
        let sizes_len = 3 * (parts - 1);
        let sizes = rest.get(..sizes_len).ok_or(())?;
        rest = &rest[sizes_len..];
        let mut partitions = Vec::with_capacity(parts);
        for p in 0..parts {
            let len = if p + 1 < parts {
                let s = &sizes[3 * p..3 * p + 3];
                s[0] as usize | (s[1] as usize) << 8 | (s[2] as usize) << 16
            } else {
                rest.len()
            };
            let d = rest.get(..len).ok_or(())?;
            partitions.push(Bool::new(d));
            rest = &rest[len..];
        }
        let quant = std::array::from_fn(|s| {
            let base = if !self.seg_enabled {
                q_index
            } else if self.seg_abs {
                self.seg_q[s]
            } else {
                q_index + self.seg_q[s]
            };
            let q = |d: i32| (base + d).clamp(0, 127) as usize;
            Quant {
                y1: [DC_QLOOKUP[q(deltas[0])], AC_QLOOKUP[q(0)]],
                y2: [
                    DC_QLOOKUP[q(deltas[1])] * 2,
                    (AC_QLOOKUP[q(deltas[2])] * 155 / 100).max(8),
                ],
                uv: [DC_QLOOKUP[q(deltas[3])].min(132), AC_QLOOKUP[q(deltas[4])]],
            }
        });
        let hdr = Hdr {
            key,
            version,
            simple_lf,
            lf_level,
            sharpness,
            quant,
            skip_prob,
            prob_intra,
            prob_last,
            prob_gf,
            update_map,
        };
        let mut cur = self.frame();
        let truncated = self.macroblocks(&hdr, &mut b, &mut partitions, &mut cur);
        if let Some(p) = saved {
            self.probs = p;
        }
        cur.width = self.width;
        cur.height = self.height;
        cur.time = time;
        cur.coding_type = if key { 1 } else { 2 };
        let cur = Arc::new(cur);
        self.pool.push(cur.clone());
        while self.pool.len() > cur.keep(POOL) {
            self.pool.remove(0);
        }
        if key {
            self.last = Some(cur.clone());
            self.golden = Some(cur.clone());
            self.alt = Some(cur.clone());
        } else {
            match copy_arf {
                1 => self.alt = self.last.clone(),
                2 => self.alt = self.golden.clone(),
                _ => {}
            }
            match copy_gf {
                1 => self.golden = self.last.clone(),
                2 => self.golden = self.alt.clone(),
                _ => {}
            }
            if refresh.0 {
                self.golden = Some(cur.clone());
            }
            if refresh.1 {
                self.alt = Some(cur.clone());
            }
            if refresh.2 {
                self.last = Some(cur.clone());
            }
        }
        if show {
            while self.out.len() >= cur.keep(MAX_QUEUED) {
                self.out.pop_front();
            }
            self.out.push_back(cur);
        }
        Ok(truncated)
    }

    /// Decodes and reconstructs every macroblock, then loop-filters the frame. Returns whether a
    /// partition ran out.
    fn macroblocks(&mut self, h: &Hdr, b: &mut Bool, parts: &mut [Bool], cur: &mut Frame) -> bool {
        let (mbw, mbh) = (self.mbw, self.mbh);
        let mut info = vec![MbInfo::default(); mbw * mbh];
        let mut lf = vec![(0u8, false); mbw * mbh];
        let mut above_nz = vec![[0u8; 9]; mbw];
        let refs = [
            None,
            self.last.clone(),
            self.golden.clone(),
            self.alt.clone(),
        ];
        for mby in 0..mbh {
            let mut left_nz = [0u8; 9];
            let np = parts.len();
            let tb = &mut parts[mby % np];
            for mbx in 0..mbw {
                let i = mby * mbw + mbx;
                let mut m = MbInfo::default();
                if h.update_map {
                    let s = &self.seg_probs;
                    self.seg_map[i] = if b.read(s[0]) {
                        2 + b.read(s[2]) as u8
                    } else {
                        b.read(s[1]) as u8
                    };
                }
                m.segment = if self.seg_enabled { self.seg_map[i] } else { 0 };
                m.skip = h.skip_prob.is_some_and(|p| b.read(p));
                if h.key {
                    self.kf_modes(b, &info, mbx, mby, &mut m);
                } else if !b.read(h.prob_intra) {
                    m.y = b.tree(&YMODE_TREE, &self.probs.ymode);
                    if m.y == B_PRED {
                        for s in &mut m.bmodes {
                            *s = b.tree(&BMODE_TREE, &BMODE_PROB);
                        }
                    } else {
                        m.bmodes = [implied_bmode(m.y); 16];
                    }
                    m.uv = b.tree(&UV_MODE_TREE, &self.probs.uvmode);
                } else {
                    m.rf = if !b.read(h.prob_last) {
                        1
                    } else if !b.read(h.prob_gf) {
                        2
                    } else {
                        3
                    };
                    self.inter_modes(b, &info, mbx, mby, &mut m);
                }
                // residual
                let mut coeffs = [[0i32; 16]; 25];
                let has_y2 = m.y != B_PRED && m.y != SPLIT;
                let mut nonzero = false;
                if !m.skip {
                    nonzero = self.tokens(
                        tb,
                        &h.quant[m.segment as usize],
                        has_y2,
                        &mut above_nz[mbx],
                        &mut left_nz,
                        &mut coeffs,
                    );
                } else {
                    let keep_y2 = (above_nz[mbx][8], left_nz[8]);
                    above_nz[mbx] = [0; 9];
                    left_nz = [0; 9];
                    if !has_y2 {
                        above_nz[mbx][8] = keep_y2.0;
                        left_nz[8] = keep_y2.1;
                    }
                }
                if has_y2 && nonzero {
                    let dc = inverse_wht(&coeffs[24]);
                    for (k, c) in coeffs.iter_mut().take(16).enumerate() {
                        c[0] = dc[k];
                    }
                }
                let ctx = Recon {
                    cur: &mut *cur,
                    mbx,
                    mby,
                    mbw,
                    sixtap: h.version == 0,
                    full_pixel: h.version == 3,
                };
                ctx.reconstruct(&m, refs[m.rf as usize].as_deref(), &coeffs, nonzero);
                lf[i] = (self.filter_level(h, &m), !(has_y2 && !nonzero));
                info[i] = m;
            }
            if tb.exhausted() || b.exhausted() {
                return true;
            }
        }
        if h.lf_level != 0 {
            loop_filter(cur, mbw, mbh, &lf, h);
        }
        false
    }

    fn kf_modes(&self, b: &mut Bool, info: &[MbInfo], mbx: usize, mby: usize, m: &mut MbInfo) {
        m.y = b.tree(&KF_YMODE_TREE, &KF_YMODE_PROB);
        if m.y == B_PRED {
            let above = (mby > 0).then(|| &info[(mby - 1) * self.mbw + mbx]);
            let left = (mbx > 0).then(|| &info[mby * self.mbw + mbx - 1]);
            for s in 0..16 {
                let a = if s >= 4 {
                    m.bmodes[s - 4]
                } else {
                    above.map_or(B_DC, |a| a.bmodes[s + 12])
                };
                let l = if s & 3 != 0 {
                    m.bmodes[s - 1]
                } else {
                    left.map_or(B_DC, |l| l.bmodes[s + 3])
                };
                m.bmodes[s] = b.tree(&BMODE_TREE, &KF_BMODE_PROB[a as usize][l as usize]);
            }
        } else {
            m.bmodes = [implied_bmode(m.y); 16];
        }
        m.uv = b.tree(&UV_MODE_TREE, &KF_UV_MODE_PROB);
    }

    fn read_mv_component(b: &mut Bool, p: &[u8; 19]) -> i16 {
        let mut a = if b.read(p[0]) {
            let mut a = 0u32;
            for i in 0..3 {
                a += (b.read(p[9 + i]) as u32) << i;
            }
            for i in (4..10).rev() {
                a += (b.read(p[9 + i]) as u32) << i;
            }
            if a & 0xfff0 == 0 || b.read(p[9 + 3]) {
                a += 8;
            }
            a as i16
        } else {
            b.tree(&SMALL_MV_TREE, &p[2..9]) as i16
        };
        if a != 0 && b.read(p[1]) {
            a = -a;
        }
        a
    }

    fn read_mv(&self, b: &mut Bool) -> Mv {
        let row = Self::read_mv_component(b, &self.probs.mv[0]);
        let col = Self::read_mv_component(b, &self.probs.mv[1]);
        Mv { row, col }
    }

    fn inter_modes(&self, b: &mut Bool, info: &[MbInfo], mbx: usize, mby: usize, m: &mut MbInfo) {
        let mbw = self.mbw;
        let get = |x: isize, y: isize| -> Option<&MbInfo> {
            (x >= 0 && y >= 0).then(|| &info[y as usize * mbw + x as usize])
        };
        let (x, y) = (mbx as isize, mby as isize);
        let neighbours = [get(x, y - 1), get(x - 1, y), get(x - 1, y - 1)];
        // find_near_mvs (RFC 16.3)
        let mut mvs = [Mv::default(); 4];
        let mut cnt = [0i32; 4];
        let mut idx = 0usize;
        for (k, n) in neighbours.iter().enumerate() {
            let weight = if k == 2 { 1 } else { 2 };
            let Some(n) = n.filter(|n| n.rf != 0) else {
                continue;
            };
            if n.mv != Mv::default() {
                let mut v = n.mv;
                if self.sign_bias[n.rf as usize] != self.sign_bias[m.rf as usize] {
                    v = Mv {
                        row: -v.row,
                        col: -v.col,
                    };
                }
                if k == 0 || v != mvs[idx] {
                    idx += 1;
                    mvs[idx] = v;
                }
                cnt[idx] += weight;
            } else {
                cnt[0] += weight;
            }
        }
        if cnt[3] != 0 && mvs[3] == mvs[1] {
            cnt[1] += 1;
        }
        let is_split = |n: Option<&MbInfo>| n.is_some_and(|n| n.rf != 0 && n.y == SPLIT) as i32;
        cnt[3] = (is_split(neighbours[0]) + is_split(neighbours[1])) * 2 + is_split(neighbours[2]);
        if cnt[2] > cnt[1] {
            cnt.swap(1, 2);
            mvs.swap(1, 2);
        }
        if cnt[1] >= cnt[0] {
            mvs[0] = mvs[1];
        }
        let clamp = |v: Mv| -> Mv {
            let to_left = -((mbx as i32) * 64) - 64;
            let to_right = ((mbw - 1 - mbx) as i32) * 64 + 64;
            let to_top = -((mby as i32) * 64) - 64;
            let to_bottom = ((self.mbh - 1 - mby) as i32) * 64 + 64;
            Mv {
                row: (v.row as i32).clamp(to_top, to_bottom) as i16,
                col: (v.col as i32).clamp(to_left, to_right) as i16,
            }
        };
        let (best, nearest, near) = (clamp(mvs[0]), clamp(mvs[1]), clamp(mvs[2]));
        let p: [u8; 4] = std::array::from_fn(|i| MODE_CONTEXTS[cnt[i].clamp(0, 5) as usize][i]);
        m.y = if !b.read(p[0]) {
            ZERO
        } else if !b.read(p[1]) {
            NEAREST
        } else if !b.read(p[2]) {
            NEAR
        } else if !b.read(p[3]) {
            NEW
        } else {
            SPLIT
        };
        m.bmodes = [B_DC; 16];
        match m.y {
            ZERO => m.mv = Mv::default(),
            NEAREST => m.mv = nearest,
            NEAR => m.mv = near,
            NEW => {
                let d = self.read_mv(b);
                m.mv = Mv {
                    row: best.row.wrapping_add(d.row),
                    col: best.col.wrapping_add(d.col),
                };
            }
            _ => {
                let split = b.tree(&MV_PARTITION_TREE, &MVPARTITION_PROBS) as usize;
                let map = &MB_SPLITS[split];
                let above = neighbours[0];
                let left = neighbours[1];
                let sub_mv = |n: Option<&MbInfo>, s: usize| -> Mv {
                    n.filter(|n| n.rf != 0).map_or(Mv::default(), |n| n.mvs[s])
                };
                for part in 0..MB_SPLIT_COUNT[split] {
                    let k = map.iter().position(|&p| p as usize == part).unwrap_or(0);
                    let l = if k & 3 != 0 {
                        m.mvs[k - 1]
                    } else {
                        sub_mv(left, k + 3)
                    };
                    let a = if k >= 4 {
                        m.mvs[k - 4]
                    } else {
                        sub_mv(above, k + 12)
                    };
                    let ctx = if l == a {
                        if l == Mv::default() { 4 } else { 3 }
                    } else if a == Mv::default() {
                        2
                    } else if l == Mv::default() {
                        1
                    } else {
                        0
                    };
                    let v = match b.tree(&SUB_MV_REF_TREE, &SUB_MV_REF_PROB[ctx]) {
                        0 => l,
                        1 => a,
                        2 => Mv::default(),
                        _ => {
                            let d = self.read_mv(b);
                            Mv {
                                row: best.row.wrapping_add(d.row),
                                col: best.col.wrapping_add(d.col),
                            }
                        }
                    };
                    for (s, &p) in map.iter().enumerate() {
                        if p as usize == part {
                            m.mvs[s] = v;
                        }
                    }
                }
                m.mv = m.mvs[15];
                return;
            }
        }
        m.mvs = [m.mv; 16];
    }

    /// The macroblock's coefficients, dequantised; returns whether any block had a token.
    fn tokens(
        &self,
        b: &mut Bool,
        q: &Quant,
        has_y2: bool,
        above: &mut [u8; 9],
        left: &mut [u8; 9],
        out: &mut [[i32; 16]; 25],
    ) -> bool {
        let mut any = false;
        let (first, ytype) = if has_y2 {
            let ctx = (above[8] + left[8]) as usize;
            let nz = self.block(b, 1, ctx, 0, q.y2, &mut out[24]);
            above[8] = nz as u8;
            left[8] = nz as u8;
            any |= nz;
            (1, 0)
        } else {
            (0, 3)
        };
        for y in 0..4 {
            for x in 0..4 {
                let ctx = (above[x] + left[y]) as usize;
                let nz = self.block(b, ytype, ctx, first, q.y1, &mut out[y * 4 + x]);
                above[x] = nz as u8;
                left[y] = nz as u8;
                any |= nz;
            }
        }
        for plane in 0..2 {
            for y in 0..2 {
                for x in 0..2 {
                    let (ai, li) = (4 + plane * 2 + x, 4 + plane * 2 + y);
                    let ctx = (above[ai] + left[li]) as usize;
                    let nz = self.block(b, 2, ctx, 0, q.uv, &mut out[16 + plane * 4 + y * 2 + x]);
                    above[ai] = nz as u8;
                    left[li] = nz as u8;
                    any |= nz;
                }
            }
        }
        any
    }

    /// One block's tokens (RFC 13.2-13.3); returns whether it had any (not an immediate EOB).
    fn block(
        &self,
        b: &mut Bool,
        ty: usize,
        ctx: usize,
        first: usize,
        dq: [i32; 2],
        out: &mut [i32; 16],
    ) -> bool {
        let probs = &self.probs.coeff[ty];
        let mut i = first;
        let mut p = &probs[COEFF_BANDS[i] as usize][ctx];
        if !b.read(p[0]) {
            return false;
        }
        loop {
            // after a zero no end of block can follow
            while !b.read(p[1]) {
                i += 1;
                if i == 16 {
                    return true;
                }
                p = &probs[COEFF_BANDS[i] as usize][0];
            }
            let (v, next_ctx) = if !b.read(p[2]) {
                (1, 1)
            } else {
                let v = if !b.read(p[3]) {
                    if !b.read(p[4]) {
                        2
                    } else {
                        3 + b.read(p[5]) as i32
                    }
                } else if !b.read(p[6]) {
                    if !b.read(p[7]) {
                        5 + extra(b, &PCAT1)
                    } else {
                        7 + extra(b, &PCAT2)
                    }
                } else if !b.read(p[8]) {
                    if !b.read(p[9]) {
                        11 + extra(b, &PCAT3)
                    } else {
                        19 + extra(b, &PCAT4)
                    }
                } else if !b.read(p[10]) {
                    35 + extra(b, &PCAT5)
                } else {
                    67 + extra(b, &PCAT6)
                };
                (v, 2)
            };
            let v = if b.read(128) { -v } else { v };
            out[ZIGZAG[i]] = (v * dq[(i > 0) as usize]) as i16 as i32;
            i += 1;
            if i == 16 {
                return true;
            }
            p = &probs[COEFF_BANDS[i] as usize][next_ctx];
            if !b.read(p[0]) {
                return true;
            }
        }
    }

    fn filter_level(&self, h: &Hdr, m: &MbInfo) -> u8 {
        let mut level = h.lf_level;
        if self.seg_enabled {
            level = if self.seg_abs {
                self.seg_lf[m.segment as usize]
            } else {
                level + self.seg_lf[m.segment as usize]
            };
            level = level.clamp(0, 63);
        }
        if self.lf_delta {
            level += self.ref_lf[m.rf as usize];
            level += match (m.rf, m.y) {
                (0, B_PRED) => self.mode_lf[0],
                (0, _) => 0,
                (_, ZERO) => self.mode_lf[1],
                (_, SPLIT) => self.mode_lf[3],
                _ => self.mode_lf[2],
            };
        }
        level.clamp(0, 63) as u8
    }
}

fn implied_bmode(y: u8) -> u8 {
    match y {
        V_PRED => B_VE,
        H_PRED => B_HE,
        TM_PRED => B_TM,
        _ => B_DC,
    }
}

fn extra(b: &mut Bool, p: &[u8]) -> i32 {
    p.iter().fold(0, |v, &pr| v + v + b.read(pr) as i32)
}

/// Inverse Walsh-Hadamard transform of the Y2 block (RFC 14.3): the 16 luma DC values.
fn inverse_wht(c: &[i32; 16]) -> [i32; 16] {
    let mut t = [0i32; 16];
    for i in 0..4 {
        let a1 = c[i] + c[12 + i];
        let b1 = c[4 + i] + c[8 + i];
        let c1 = c[4 + i] - c[8 + i];
        let d1 = c[i] - c[12 + i];
        t[i] = (a1 + b1) as i16 as i32;
        t[4 + i] = (c1 + d1) as i16 as i32;
        t[8 + i] = (a1 - b1) as i16 as i32;
        t[12 + i] = (d1 - c1) as i16 as i32;
    }
    let mut o = [0i32; 16];
    for i in 0..4 {
        let r = &t[4 * i..4 * i + 4];
        let a1 = r[0] + r[3];
        let b1 = r[1] + r[2];
        let c1 = r[1] - r[2];
        let d1 = r[0] - r[3];
        o[4 * i] = ((a1 + b1 + 3) >> 3) as i16 as i32;
        o[4 * i + 1] = ((c1 + d1 + 3) >> 3) as i16 as i32;
        o[4 * i + 2] = ((a1 - b1 + 3) >> 3) as i16 as i32;
        o[4 * i + 3] = ((d1 - c1 + 3) >> 3) as i16 as i32;
    }
    o
}

/// Inverse DCT of one 4x4 block (RFC 14.4), added to the prediction in dst.
fn idct_add(c: &[i32; 16], dst: &mut [u8], off: usize, stride: usize) {
    const C1: i32 = 20091;
    const S1: i32 = 35468;
    let mut t = [0i32; 16];
    for i in 0..4 {
        let a1 = c[i] + c[8 + i];
        let b1 = c[i] - c[8 + i];
        let c1 = ((c[4 + i] * S1) >> 16) - (c[12 + i] + ((c[12 + i] * C1) >> 16));
        let d1 = (c[4 + i] + ((c[4 + i] * C1) >> 16)) + ((c[12 + i] * S1) >> 16);
        t[i] = (a1 + d1) as i16 as i32;
        t[12 + i] = (a1 - d1) as i16 as i32;
        t[4 + i] = (b1 + c1) as i16 as i32;
        t[8 + i] = (b1 - c1) as i16 as i32;
    }
    for r in 0..4 {
        let x = &t[4 * r..4 * r + 4];
        let a1 = x[0] + x[2];
        let b1 = x[0] - x[2];
        let c1 = ((x[1] * S1) >> 16) - (x[3] + ((x[3] * C1) >> 16));
        let d1 = (x[1] + ((x[1] * C1) >> 16)) + ((x[3] * S1) >> 16);
        let v = [
            (a1 + d1 + 4) >> 3,
            (b1 + c1 + 4) >> 3,
            (b1 - c1 + 4) >> 3,
            (a1 - d1 + 4) >> 3,
        ];
        let row = &mut dst[off + r * stride..off + r * stride + 4];
        for (p, d) in row.iter_mut().zip(v) {
            *p = (*p as i32 + d).clamp(0, 255) as u8;
        }
    }
}

struct Recon<'a> {
    cur: &'a mut Frame,
    mbx: usize,
    mby: usize,
    mbw: usize,
    sixtap: bool,
    full_pixel: bool,
}

#[inline]
fn avg2(a: u8, b: u8) -> u8 {
    ((a as u32 + b as u32 + 1) >> 1) as u8
}
#[inline]
fn avg3(a: u8, b: u8, c: u8) -> u8 {
    ((a as u32 + 2 * b as u32 + c as u32 + 2) >> 2) as u8
}

impl Recon<'_> {
    fn reconstruct(
        mut self,
        m: &MbInfo,
        reference: Option<&Frame>,
        coeffs: &[[i32; 16]; 25],
        nonzero: bool,
    ) {
        let (s, cs) = (self.cur.stride, self.cur.cstride());
        let (x0, y0) = (self.mbx * 16, self.mby * 16);
        let lo = y0 * s + x0;
        if m.rf == 0 {
            if m.y == B_PRED {
                for k in 0..16 {
                    let (bx, by) = (x0 + 4 * (k & 3), y0 + 4 * (k >> 2));
                    self.subblock_pred(m.bmodes[k], bx, by, k);
                    if nonzero {
                        idct_add(&coeffs[k], &mut self.cur.y, by * s + bx, s);
                    }
                }
            } else {
                intra_pred(&mut self.cur.y, s, x0, y0, 16, m.y);
                if nonzero {
                    for k in 0..16 {
                        idct_add(
                            &coeffs[k],
                            &mut self.cur.y,
                            lo + 4 * (k >> 2) * s + 4 * (k & 3),
                            s,
                        );
                    }
                }
            }
            let (cx, cy) = (self.mbx * 8, self.mby * 8);
            intra_pred(&mut self.cur.u, cs, cx, cy, 8, m.uv);
            intra_pred(&mut self.cur.v, cs, cx, cy, 8, m.uv);
        } else if let Some(r) = reference {
            self.inter_pred(m, r);
            if nonzero {
                for k in 0..16 {
                    idct_add(
                        &coeffs[k],
                        &mut self.cur.y,
                        lo + 4 * (k >> 2) * s + 4 * (k & 3),
                        s,
                    );
                }
            }
        }
        if nonzero {
            let co = self.mby * 8 * cs + self.mbx * 8;
            for k in 0..4 {
                let o = co + 4 * (k >> 1) * cs + 4 * (k & 1);
                idct_add(&coeffs[16 + k], &mut self.cur.u, o, cs);
                idct_add(&coeffs[20 + k], &mut self.cur.v, o, cs);
            }
        }
    }

    /// One 4x4 intra subblock prediction (RFC 12.3) at (bx, by), subblock k of the macroblock;
    /// the edges are the unfiltered reconstruction (127 above the frame, 129 left of it).
    fn subblock_pred(&mut self, mode: u8, bx: usize, by: usize, k: usize) {
        let s = self.cur.stride;
        let y = &self.cur.y;
        let px = |x: usize, yy: usize| y[yy * s + x];
        // a[0] is the corner, a[1..9] the row above and above-right
        let mut a = [127u8; 9];
        if by > 0 {
            a[0] = if bx > 0 { px(bx - 1, by - 1) } else { 129 };
            for c in 0..4 {
                a[1 + c] = px(bx + c, by - 1);
            }
        }
        if k & 3 == 3 {
            // the right column takes the row above the macroblock, right of it
            let ry = self.mby * 16;
            if ry > 0 {
                if self.mbx + 1 == self.mbw {
                    a[5..9].fill(px(bx + 3, ry - 1));
                } else {
                    for c in 0..4 {
                        a[5 + c] = px(bx + 4 + c, ry - 1);
                    }
                }
            }
        } else if by > 0 {
            for c in 0..4 {
                a[5 + c] = px(bx + 4 + c, by - 1);
            }
        }
        let mut l = [129u8; 4];
        if bx > 0 {
            for (r, v) in l.iter_mut().enumerate() {
                *v = px(bx - 1, by + r);
            }
        }
        let p = a[0];
        let at = |i: usize| a[1 + i];
        let e = [l[3], l[2], l[1], l[0], p, at(0), at(1), at(2), at(3)];
        let mut out = [[0u8; 4]; 4];
        match mode {
            B_DC => {
                let v = ((0..4).map(|i| at(i) as u32 + l[i] as u32).sum::<u32>() + 4) >> 3;
                out = [[v as u8; 4]; 4];
            }
            B_TM => {
                for (r, row) in out.iter_mut().enumerate() {
                    for (c, o) in row.iter_mut().enumerate() {
                        *o = (l[r] as i32 + at(c) as i32 - p as i32).clamp(0, 255) as u8;
                    }
                }
            }
            B_VE => {
                for c in 0..4 {
                    let v = avg3(a[c], a[c + 1], a[c + 2]);
                    for row in &mut out {
                        row[c] = v;
                    }
                }
            }
            B_HE => {
                let rows = [
                    avg3(p, l[0], l[1]),
                    avg3(l[0], l[1], l[2]),
                    avg3(l[1], l[2], l[3]),
                    avg3(l[2], l[3], l[3]),
                ];
                for (r, row) in out.iter_mut().enumerate() {
                    *row = [rows[r]; 4];
                }
            }
            B_LD => {
                for (r, row) in out.iter_mut().enumerate() {
                    for (c, o) in row.iter_mut().enumerate() {
                        let i = r + c;
                        *o = if i == 6 {
                            avg3(at(6), at(7), at(7))
                        } else {
                            avg3(at(i), at(i + 1), at(i + 2))
                        };
                    }
                }
            }
            B_RD => {
                for (r, row) in out.iter_mut().enumerate() {
                    for (c, o) in row.iter_mut().enumerate() {
                        let i = 4 - r + c;
                        *o = avg3(e[i - 1], e[i], e[i + 1]);
                    }
                }
            }
            B_VR => {
                let a3 = |i: usize| avg3(e[i - 1], e[i], e[i + 1]);
                let a2 = |i: usize| avg2(e[i], e[i + 1]);
                out[3][0] = a3(2);
                out[2][0] = a3(3);
                (out[3][1], out[1][0]) = (a3(4), a3(4));
                (out[2][1], out[0][0]) = (a2(4), a2(4));
                (out[3][2], out[1][1]) = (a3(5), a3(5));
                (out[2][2], out[0][1]) = (a2(5), a2(5));
                (out[3][3], out[1][2]) = (a3(6), a3(6));
                (out[2][3], out[0][2]) = (a2(6), a2(6));
                out[1][3] = a3(7);
                out[0][3] = a2(7);
            }
            B_VL => {
                let a3 = |i: usize| avg3(at(i - 1), at(i), at(i + 1));
                let a2 = |i: usize| avg2(at(i), at(i + 1));
                out[0][0] = a2(0);
                out[1][0] = a3(1);
                (out[2][0], out[0][1]) = (a2(1), a2(1));
                (out[1][1], out[3][0]) = (a3(2), a3(2));
                (out[2][1], out[0][2]) = (a2(2), a2(2));
                (out[3][1], out[1][2]) = (a3(3), a3(3));
                (out[2][2], out[0][3]) = (a2(3), a2(3));
                (out[3][2], out[1][3]) = (a3(4), a3(4));
                out[2][3] = a3(5);
                out[3][3] = a3(6);
            }
            B_HD => {
                let a3 = |i: usize| avg3(e[i - 1], e[i], e[i + 1]);
                let a2 = |i: usize| avg2(e[i], e[i + 1]);
                out[3][0] = a2(0);
                out[3][1] = a3(1);
                (out[2][0], out[3][2]) = (a2(1), a2(1));
                (out[2][1], out[3][3]) = (a3(2), a3(2));
                (out[2][2], out[1][0]) = (a2(2), a2(2));
                (out[2][3], out[1][1]) = (a3(3), a3(3));
                (out[1][2], out[0][0]) = (a2(3), a2(3));
                (out[1][3], out[0][1]) = (a3(4), a3(4));
                out[0][2] = a3(5);
                out[0][3] = a3(6);
            }
            _ => {
                out[0][0] = avg2(l[0], l[1]);
                out[0][1] = avg3(l[0], l[1], l[2]);
                (out[0][2], out[1][0]) = (avg2(l[1], l[2]), avg2(l[1], l[2]));
                (out[0][3], out[1][1]) = (avg3(l[1], l[2], l[3]), avg3(l[1], l[2], l[3]));
                (out[1][2], out[2][0]) = (avg2(l[2], l[3]), avg2(l[2], l[3]));
                (out[1][3], out[2][1]) = (avg3(l[2], l[3], l[3]), avg3(l[2], l[3], l[3]));
                out[2][2] = l[3];
                out[2][3] = l[3];
                out[3] = [l[3]; 4];
            }
        }
        for (r, row) in out.iter().enumerate() {
            let o = (by + r) * s + bx;
            self.cur.y[o..o + 4].copy_from_slice(row);
        }
    }

    /// Inter prediction of the macroblock from reference r (RFC 18).
    fn inter_pred(&mut self, m: &MbInfo, r: &Frame) {
        let (s, cs) = (r.stride, r.cstride());
        let (w, h) = (r.stride as i32, r.rows as i32);
        let (x0, y0) = ((self.mbx * 16) as i32, (self.mby * 16) as i32);
        let (cx0, cy0) = (x0 / 2, y0 / 2);
        let six = self.sixtap;
        let mask = if self.full_pixel { !7 } else { !0 };
        let cur = &mut *self.cur;
        if m.y != SPLIT {
            let v = m.mv;
            let (row, col) = (v.row as i32, v.col as i32);
            let off = (y0 as usize) * s + x0 as usize;
            mc(
                &mut cur.y,
                off,
                s,
                &r.y,
                s,
                w,
                h,
                x0 + (col >> 2),
                y0 + (row >> 2),
                16,
                16,
                ((col & 3) * 2) as usize,
                ((row & 3) * 2) as usize,
                six,
            );
            let (crow, ccol) = (row & mask, col & mask);
            let coff = (cy0 as usize) * cs + cx0 as usize;
            for (dst, src) in [(&mut cur.u, &r.u), (&mut cur.v, &r.v)] {
                mc(
                    dst,
                    coff,
                    cs,
                    src,
                    cs,
                    w / 2,
                    h / 2,
                    cx0 + (ccol >> 3),
                    cy0 + (crow >> 3),
                    8,
                    8,
                    (ccol & 7) as usize,
                    (crow & 7) as usize,
                    six,
                );
            }
            return;
        }
        for k in 0..16 {
            let v = m.mvs[k];
            let (row, col) = (v.row as i32, v.col as i32);
            let (bx, by) = (x0 + 4 * (k as i32 & 3), y0 + 4 * (k as i32 >> 2));
            let off = by as usize * s + bx as usize;
            mc(
                &mut cur.y,
                off,
                s,
                &r.y,
                s,
                w,
                h,
                bx + (col >> 2),
                by + (row >> 2),
                4,
                4,
                ((col & 3) * 2) as usize,
                ((row & 3) * 2) as usize,
                six,
            );
        }
        for j in 0..2 {
            for i in 0..2 {
                let ks = [
                    8 * j + 2 * i,
                    8 * j + 2 * i + 1,
                    8 * j + 2 * i + 4,
                    8 * j + 2 * i + 5,
                ];
                // RFC 17.4: the four luma vectors summed in eighth luma pels (twice our
                // quarter pels), divided by 8 rounding away from zero: eighth chroma pels
                let avg = |f: fn(&Mv) -> i16| {
                    let t: i32 = ks.iter().map(|&k| 2 * f(&m.mvs[k]) as i32).sum();
                    (if t >= 0 {
                        (t + 4) >> 3
                    } else {
                        -((-t + 4) >> 3)
                    }) & mask
                };
                let crow = avg(|v| v.row);
                let ccol = avg(|v| v.col);
                let (bx, by) = (cx0 + 4 * i as i32, cy0 + 4 * j as i32);
                let off = by as usize * cs + bx as usize;
                for (dst, src) in [(&mut cur.u, &r.u), (&mut cur.v, &r.v)] {
                    mc(
                        dst,
                        off,
                        cs,
                        src,
                        cs,
                        w / 2,
                        h / 2,
                        bx + (ccol >> 3),
                        by + (crow >> 3),
                        4,
                        4,
                        (ccol & 7) as usize,
                        (crow & 7) as usize,
                        six,
                    );
                }
            }
        }
    }
}

/// Sub-pixel prediction of a w x h block whose whole-pixel origin is (x, y) in a plane of
/// pw x ph, fractions fx, fy in eighths (RFC 18.3), into dst at off.
#[allow(
    clippy::too_many_arguments,
    reason = "mirrors the spec routine signature"
)]
fn mc(
    dst: &mut [u8],
    off: usize,
    dstride: usize,
    src: &[u8],
    sstride: usize,
    pw: i32,
    ph: i32,
    x: i32,
    y: i32,
    w: usize,
    h: usize,
    fx: usize,
    fy: usize,
    sixtap: bool,
) {
    const T: usize = 21;
    let mut t = [0u8; T * T];
    for r in 0..h + 5 {
        let yy = (y - 2 + r as i32).clamp(0, ph - 1) as usize;
        let row = &src[yy * sstride..];
        for c in 0..w + 5 {
            t[r * T + c] = row[(x - 2 + c as i32).clamp(0, pw - 1) as usize];
        }
    }
    if fx == 0 && fy == 0 {
        for r in 0..h {
            dst[off + r * dstride..off + r * dstride + w]
                .copy_from_slice(&t[(r + 2) * T + 2..(r + 2) * T + 2 + w]);
        }
        return;
    }
    let mut first = [0u8; T * T];
    if sixtap {
        let fh = &SIXTAP[fx];
        for r in 0..h + 5 {
            for c in 0..w {
                let s: i32 = (0..6).map(|k| t[r * T + c + k] as i32 * fh[k]).sum();
                first[r * T + c] = ((s + 64) >> 7).clamp(0, 255) as u8;
            }
        }
        let fv = &SIXTAP[fy];
        for r in 0..h {
            for c in 0..w {
                let s: i32 = (0..6).map(|k| first[(r + k) * T + c] as i32 * fv[k]).sum();
                dst[off + r * dstride + c] = ((s + 64) >> 7).clamp(0, 255) as u8;
            }
        }
    } else {
        let (h0, h1) = (BILINEAR[fx][2], BILINEAR[fx][3]);
        for r in 0..h + 1 {
            for c in 0..w {
                let i = (r + 2) * T + c + 2;
                first[r * T + c] = ((t[i] as i32 * h0 + t[i + 1] as i32 * h1 + 64) >> 7) as u8;
            }
        }
        let (v0, v1) = (BILINEAR[fy][2], BILINEAR[fy][3]);
        for r in 0..h {
            for c in 0..w {
                let s = first[r * T + c] as i32 * v0 + first[(r + 1) * T + c] as i32 * v1;
                dst[off + r * dstride + c] = ((s + 64) >> 7) as u8;
            }
        }
    }
}

/// 16x16 luma or 8x8 chroma intra prediction (RFC 12.2) at (x0, y0) of a plane.
fn intra_pred(p: &mut [u8], s: usize, x0: usize, y0: usize, n: usize, mode: u8) {
    let mut above = [127u8; 16];
    let mut left = [129u8; 16];
    if y0 > 0 {
        above[..n].copy_from_slice(&p[(y0 - 1) * s + x0..(y0 - 1) * s + x0 + n]);
    }
    if x0 > 0 {
        for r in 0..n {
            left[r] = p[(y0 + r) * s + x0 - 1];
        }
    }
    let corner = if y0 == 0 {
        127
    } else if x0 == 0 {
        129
    } else {
        p[(y0 - 1) * s + x0 - 1]
    };
    let shift = if n == 16 { 4 } else { 3 };
    for r in 0..n {
        for c in 0..n {
            let v = match mode {
                V_PRED => above[c],
                H_PRED => left[r],
                TM_PRED => (left[r] as i32 + above[c] as i32 - corner as i32).clamp(0, 255) as u8,
                _ => {
                    let (sa, sl) = (
                        above[..n].iter().map(|&v| v as u32).sum::<u32>(),
                        left[..n].iter().map(|&v| v as u32).sum::<u32>(),
                    );
                    match (x0 > 0, y0 > 0) {
                        (true, true) => ((sa + sl + (1 << shift)) >> (shift + 1)) as u8,
                        (false, true) => ((sa + (1 << (shift - 1))) >> shift) as u8,
                        (true, false) => ((sl + (1 << (shift - 1))) >> shift) as u8,
                        _ => 128,
                    }
                }
            };
            p[(y0 + r) * s + x0 + c] = v;
        }
    }
}

#[inline]
fn c8(v: i32) -> i32 {
    v.clamp(-128, 127)
}

/// Filters one edge of n positions: p3..p0 | q0..q3 lie at start + k * across (k = -4..4), the
/// positions at start + i * along. kind: 0 simple, 1 subblock (normal), 2 macroblock (normal).
#[allow(
    clippy::too_many_arguments,
    reason = "mirrors the spec routine signature"
)]
fn filter_edge(
    b: &mut [u8],
    start: usize,
    across: usize,
    along: usize,
    n: usize,
    kind: u8,
    edge: i32,
    interior: i32,
    hev_t: i32,
) {
    for i in 0..n {
        let o = start + i * along;
        let at = |k: isize| (o as isize + k * across as isize) as usize;
        let px = |k: isize| b[at(k)] as i32;
        let (p1, p0, q0, q1) = (px(-2), px(-1), px(0), px(1));
        if (p0 - q0).abs() * 2 + (p1 - q1).abs() / 2 > edge {
            continue;
        }
        let (ps1, ps0, qs0, qs1) = (p1 - 128, p0 - 128, q0 - 128, q1 - 128);
        if kind == 0 {
            let f = c8(c8(ps1 - qs1) + 3 * (qs0 - ps0));
            let f1 = c8(f + 4) >> 3;
            let f2 = c8(f + 3) >> 3;
            b[at(0)] = (c8(qs0 - f1) + 128) as u8;
            b[at(-1)] = (c8(ps0 + f2) + 128) as u8;
            continue;
        }
        let (p3, p2, q2, q3) = (px(-4), px(-3), px(2), px(3));
        if [(p3, p2), (p2, p1), (p1, p0), (q1, q0), (q2, q1), (q3, q2)]
            .iter()
            .any(|(a, b)| (a - b).abs() > interior)
        {
            continue;
        }
        let hev = (p1 - p0).abs() > hev_t || (q1 - q0).abs() > hev_t;
        if kind == 1 {
            let f = c8(if hev { c8(ps1 - qs1) } else { 0 } + 3 * (qs0 - ps0));
            let f1 = c8(f + 4) >> 3;
            let f2 = c8(f + 3) >> 3;
            b[at(0)] = (c8(qs0 - f1) + 128) as u8;
            b[at(-1)] = (c8(ps0 + f2) + 128) as u8;
            if !hev {
                let a = (f1 + 1) >> 1;
                b[at(1)] = (c8(qs1 - a) + 128) as u8;
                b[at(-2)] = (c8(ps1 + a) + 128) as u8;
            }
            continue;
        }
        let w = c8(c8(ps1 - qs1) + 3 * (qs0 - ps0));
        if hev {
            let f1 = c8(w + 4) >> 3;
            let f2 = c8(w + 3) >> 3;
            b[at(0)] = (c8(qs0 - f1) + 128) as u8;
            b[at(-1)] = (c8(ps0 + f2) + 128) as u8;
        } else {
            let (ps2, qs2) = (p2 - 128, q2 - 128);
            let a = c8((27 * w + 63) >> 7);
            b[at(0)] = (c8(qs0 - a) + 128) as u8;
            b[at(-1)] = (c8(ps0 + a) + 128) as u8;
            let a = c8((18 * w + 63) >> 7);
            b[at(1)] = (c8(qs1 - a) + 128) as u8;
            b[at(-2)] = (c8(ps1 + a) + 128) as u8;
            let a = c8((9 * w + 63) >> 7);
            b[at(2)] = (c8(qs2 - a) + 128) as u8;
            b[at(-3)] = (c8(ps2 + a) + 128) as u8;
        }
    }
}

/// The loop filter over the whole reconstructed frame, macroblocks in raster order (RFC 15).
fn loop_filter(f: &mut Frame, mbw: usize, mbh: usize, lf: &[(u8, bool)], h: &Hdr) {
    let (s, cs) = (f.stride, f.cstride());
    for mby in 0..mbh {
        for mbx in 0..mbw {
            let (level, inner) = lf[mby * mbw + mbx];
            if level == 0 {
                continue;
            }
            let level = level as i32;
            let sh = h.sharpness;
            let mut interior = level >> ((sh > 0) as i32 + (sh > 4) as i32);
            if sh > 0 {
                interior = interior.min(9 - sh);
            }
            let interior = interior.max(1);
            let hev = match (h.key, level) {
                (_, 40..) => 2 + !h.key as i32,
                (false, 20..) => 2,
                (_, 15..) => 1,
                _ => 0,
            };
            let mbe = (level + 2) * 2 + interior;
            let sbe = level * 2 + interior;
            let (y0, c0) = (mby * 16 * s + mbx * 16, mby * 8 * cs + mbx * 8);
            if h.simple_lf {
                if mbx > 0 {
                    filter_edge(&mut f.y, y0, 1, s, 16, 0, mbe, 0, 0);
                }
                if inner {
                    for x in [4, 8, 12] {
                        filter_edge(&mut f.y, y0 + x, 1, s, 16, 0, sbe, 0, 0);
                    }
                }
                if mby > 0 {
                    filter_edge(&mut f.y, y0, s, 1, 16, 0, mbe, 0, 0);
                }
                if inner {
                    for y in [4, 8, 12] {
                        filter_edge(&mut f.y, y0 + y * s, s, 1, 16, 0, sbe, 0, 0);
                    }
                }
                continue;
            }
            if mbx > 0 {
                filter_edge(&mut f.y, y0, 1, s, 16, 2, mbe, interior, hev);
                filter_edge(&mut f.u, c0, 1, cs, 8, 2, mbe, interior, hev);
                filter_edge(&mut f.v, c0, 1, cs, 8, 2, mbe, interior, hev);
            }
            if inner {
                for x in [4, 8, 12] {
                    filter_edge(&mut f.y, y0 + x, 1, s, 16, 1, sbe, interior, hev);
                }
                filter_edge(&mut f.u, c0 + 4, 1, cs, 8, 1, sbe, interior, hev);
                filter_edge(&mut f.v, c0 + 4, 1, cs, 8, 1, sbe, interior, hev);
            }
            if mby > 0 {
                filter_edge(&mut f.y, y0, s, 1, 16, 2, mbe, interior, hev);
                filter_edge(&mut f.u, c0, cs, 1, 8, 2, mbe, interior, hev);
                filter_edge(&mut f.v, c0, cs, 1, 8, 2, mbe, interior, hev);
            }
            if inner {
                for y in [4, 8, 12] {
                    filter_edge(&mut f.y, y0 + y * s, s, 1, 16, 1, sbe, interior, hev);
                }
                filter_edge(&mut f.u, c0 + 4 * cs, cs, 1, 8, 1, sbe, interior, hev);
                filter_edge(&mut f.v, c0 + 4 * cs, cs, 1, 8, 1, sbe, interior, hev);
            }
        }
    }
}

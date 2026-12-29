//! Our own MPEG-2 video decoder (ISO/IEC 13818-2 = ITU-T H.262, Main Profile: 4:2:0, frame
//! and field pictures, frame/field/16x8/dual-prime prediction, field and frame DCT), written from
//! the specification's syntax (6.2), semantics (6.3) and decoding process (7.1-7.6). Portable Rust,
//! host-tested; the native side runs it behind abi::CREATE_MPEG_VIDEO when VMMATE_MEDIA_GAPS=1
//! (MPEG-1 streams stay on VideoToolbox). FFmpeg is only an oracle for the tests (decoded
//! reference pictures compared by PSNR); no FFmpeg code is read, copied or linked.
//!
//! Input is untrusted: every bitstream read is bounds-checked (reads past the end yield zeros and
//! end the slice), picture sizes are capped at MAX_SIDE, coefficient positions and motion
//! vectors are range-checked, and prediction clamps reference coordinates to the picture (a
//! vector pointing outside, which conforming streams never send, reads edge samples). A broken
//! slice ends early; what it did not reach keeps the previous picture's content (each picture
//! starts as a copy of the newest reference).
//!
//! Output is in display order: B pictures as soon as they are decoded, I and P pictures when the
//! next reference picture completes (or at drain), each with the time its first access unit
//! came with.

mod tables;

use crate::convert::Planes;
use std::collections::VecDeque;
use std::sync::Arc;
use tables::*;

/// Largest picture side accepted.
pub const MAX_SIDE: u32 = 4096;
/// Pictures kept ready before the oldest is dropped (a caller that never pops cannot grow it).
pub const MAX_QUEUED: usize = 16;
/// Retired pictures kept for reuse.
const POOL: usize = 6;
/// Bytes of queued (or pooled) pictures before fewer are kept: a few stream bytes can make a
/// 4096x4096 picture, so the counts above shrink for large pictures (at least 2 each).
const KEEP_BYTES: usize = 64 << 20;

const I_TYPE: u8 = 1;
const P_TYPE: u8 = 2;
const B_TYPE: u8 = 3;
const TOP: u8 = 1;
const BOTTOM: u8 = 2;
const FRAME: u8 = 3;

/// A decoded picture: planar 4:2:0, planes sized to whole macroblocks.
pub struct Frame {
    pub y: Vec<u8>,
    pub u: Vec<u8>,
    pub v: Vec<u8>,
    /// Luma row bytes (macroblock columns * 16); chroma rows are half of it.
    pub stride: usize,
    /// Luma rows (macroblock rows * 16).
    pub rows: usize,
    /// The display size (horizontal_size / vertical_size).
    pub width: u32,
    pub height: u32,
    /// (time, duration) in 100 ns of the access unit the picture began in, if it had one.
    pub time: Option<(i64, i64)>,
    pub rate: Option<(u32, u32)>,
    pub coding_type: u8,
    pub progressive: bool,
    pub top_field_first: bool,
}

impl Frame {
    /// How many pictures of this size to keep, at most `most`: KEEP_BYTES worth, at least 2.
    pub fn keep(&self, most: usize) -> usize {
        (KEEP_BYTES / (self.y.len() * 3 / 2).max(1)).clamp(2, most)
    }

    pub fn new(stride: usize, rows: usize) -> Frame {
        Frame {
            y: vec![16; stride * rows],
            u: vec![128; stride * rows / 4],
            v: vec![128; stride * rows / 4],
            stride,
            rows,
            width: 0,
            height: 0,
            time: None,
            rate: None,
            coding_type: 0,
            progressive: true,
            top_field_first: true,
        }
    }

    pub fn cstride(&self) -> usize {
        self.stride / 2
    }

    /// The interleaved CbCr plane NV12 wants (cstride * 2 bytes per row).
    pub fn nv12_uv(&self) -> Vec<u8> {
        let mut uv = vec![0u8; self.u.len() * 2];
        for (i, (u, v)) in self.u.iter().zip(&self.v).enumerate() {
            uv[2 * i] = *u;
            uv[2 * i + 1] = *v;
        }
        uv
    }

    /// The visible picture as NV12 planes (size rounded down to even), uv from [Frame::nv12_uv].
    pub fn planes<'a>(&'a self, uv: &'a [u8]) -> Planes<'a> {
        Planes {
            y: &self.y,
            y_stride: self.stride,
            uv,
            uv_stride: self.stride,
            width: (self.width & !1) as usize,
            height: (self.height & !1) as usize,
        }
    }
}

#[derive(Clone)]
struct Seq {
    hsize: u32,
    vsize: u32,
    rate_code: u8,
    rate: Option<(u32, u32)>,
    progressive: bool,
    chroma: u8,
    mpeg2: bool,
    intra_q: [u8; 64],
    inter_q: [u8; 64],
}

impl Seq {
    fn mb_cols(&self) -> usize {
        self.hsize.div_ceil(16) as usize
    }
    fn mb_rows(&self) -> usize {
        if self.progressive {
            self.vsize.div_ceil(16) as usize
        } else {
            2 * self.vsize.div_ceil(32) as usize
        }
    }
}

#[derive(Clone, Copy, Default)]
struct Pic {
    ty: u8,
    f_code: [[u8; 2]; 2],
    dc_prec: u8,
    structure: u8,
    tff: bool,
    frame_pred_frame_dct: bool,
    concealment: bool,
    q_scale_type: bool,
    intra_vlc: bool,
    alternate_scan: bool,
    progressive_frame: bool,
    ext: bool,
}

/// Where a prediction reads from.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Src {
    Prev,
    Last,
    Cur,
}

#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum Kind {
    #[default]
    Frame,
    FieldInFrame,
    DualFrame,
    Field,
    Field16x8,
    DualField,
}

#[derive(Clone, Copy, Default)]
struct Motion {
    fwd: bool,
    bwd: bool,
    kind: Kind,
    /// [r][s][t]: vector r (0/1), direction s (0 forward, 1 backward), component t (0 x, 1 y).
    mv: [[[i32; 2]; 2]; 2],
    /// motion_vertical_field_select[r][s].
    fs: [[u8; 2]; 2],
    dmv: [i32; 2],
}

/// The picture state a slice needs.
struct Ctx<'a> {
    seq: &'a Seq,
    pic: &'a Pic,
    cur: &'a mut Frame,
    prev: Option<&'a Frame>,
    last: Option<&'a Frame>,
    second_field: bool,
    mbw: usize,
    /// Macroblock rows of this picture (half the frame's for a field picture).
    mbh: usize,
}

/// The decoding state of one slice.
struct SliceState {
    qscale: i32,
    dc: [i32; 3],
    pmv: [[[i32; 2]; 2]; 2],
    last: Motion,
    last_intra: bool,
}

struct Bits<'a> {
    d: &'a [u8],
    pos: usize,
}

impl<'a> Bits<'a> {
    fn new(d: &'a [u8]) -> Self {
        Bits { d, pos: 0 }
    }
    #[inline]
    fn peek(&self, n: u32) -> u32 {
        let byte = self.pos >> 3;
        let w = match self.d.get(byte..byte + 8) {
            Some(s) => u64::from_be_bytes(s.try_into().unwrap_or([0; 8])),
            None => (0..8).fold(0u64, |w, i| {
                w << 8 | self.d.get(byte + i).copied().unwrap_or(0) as u64
            }),
        };
        ((w << (self.pos & 7)) >> (64 - n)) as u32
    }
    #[inline]
    fn skip(&mut self, n: u32) {
        self.pos += n as usize;
    }
    #[inline]
    fn get(&mut self, n: u32) -> u32 {
        let v = self.peek(n);
        self.skip(n);
        v
    }
    fn overrun(&self) -> bool {
        self.pos > self.d.len() * 8
    }
    #[inline]
    fn vlc(&mut self, t: &Vlc) -> Result<i16, ()> {
        let (v, l) = t.lookup(self.peek(t.bits));
        if l == 0 {
            return Err(());
        }
        self.skip(l as u32);
        Ok(v)
    }
}

/// An MPEG-2 video decoder.
pub struct Mpeg2Decoder {
    seq: Option<Seq>,
    pic: Option<Pic>,
    /// The picture being decoded, its structure and type, and whether its first field is done.
    cur: Option<Frame>,
    cur_ty: u8,
    first_field: Option<u8>,
    /// Slices of the pending picture header go nowhere (missing references, bad header).
    skip: bool,
    began: bool,
    prev: Option<Arc<Frame>>,
    last: Option<Arc<Frame>>,
    /// last is decoded but not yet output.
    held: bool,
    closed_gop: bool,
    out: VecDeque<Arc<Frame>>,
    pool: Vec<Arc<Frame>>,
    time: Option<(i64, i64)>,
    /// Slices that ended on a bitstream error, pictures skipped.
    pub errors: u32,
    pub skipped: u32,
}

impl Default for Mpeg2Decoder {
    fn default() -> Self {
        Self::new()
    }
}

impl Mpeg2Decoder {
    pub fn new() -> Mpeg2Decoder {
        Mpeg2Decoder {
            seq: None,
            pic: None,
            cur: None,
            cur_ty: 0,
            first_field: None,
            skip: false,
            began: false,
            prev: None,
            last: None,
            held: false,
            closed_gop: false,
            out: VecDeque::new(),
            pool: vec![],
            time: None,
            errors: 0,
            skipped: 0,
        }
    }

    /// Decodes whole start-code units (an access unit: headers, a picture and its slices; a
    /// field pair may come as one unit or two). Pictures complete at the end of the data.
    pub fn push(&mut self, data: &[u8], time: Option<(i64, i64)>) {
        self.time = time;
        let starts: Vec<usize> = crate::mpegvideo::start_codes(data).collect();
        for (k, &at) in starts.iter().enumerate() {
            let end = starts.get(k + 1).copied().unwrap_or(data.len());
            let Some(&code) = data.get(at + 3) else { break };
            let body = &data[(at + 4).min(end)..end];
            match code {
                0x00 => {
                    self.end_picture();
                    self.picture_header(body);
                }
                0x01..=0xaf => {
                    if !self.began {
                        self.begin_picture();
                    }
                    if !self.skip && self.cur.is_some() && self.slice(code, body).is_err() {
                        self.errors += 1;
                    }
                }
                0xb3 => {
                    self.end_picture();
                    self.sequence_header(body);
                }
                0xb5 => self.extension(body),
                0xb7 => self.end_picture(),
                0xb8 => {
                    self.end_picture();
                    let mut b = Bits::new(body);
                    b.skip(25);
                    self.closed_gop = b.get(1) == 1;
                }
                _ => {}
            }
        }
        self.end_picture();
    }

    /// Ends the stream: the picture in progress and the held reference picture go out.
    pub fn drain(&mut self) {
        self.end_picture();
        self.complete_frame();
        if self.held {
            if let Some(l) = &self.last {
                let l = l.clone();
                self.emit(l);
            }
            self.held = false;
        }
    }

    /// Drops every picture and reference (a seek); the sequence header is kept.
    pub fn flush(&mut self) {
        self.pic = None;
        self.cur = None;
        self.first_field = None;
        self.began = false;
        self.skip = false;
        self.prev = None;
        self.last = None;
        self.held = false;
        self.out.clear();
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

    fn emit(&mut self, f: Arc<Frame>) {
        while self.out.len() >= f.keep(MAX_QUEUED) {
            self.out.pop_front();
        }
        self.out.push_back(f);
    }

    /// frame_rate_code 1..=8 (6.3.3, table 6-4).
    const RATES: [(u32, u32); 8] = [
        (24000, 1001),
        (24, 1),
        (25, 1),
        (30000, 1001),
        (30, 1),
        (50, 1),
        (60000, 1001),
        (60, 1),
    ];

    fn sequence_header(&mut self, body: &[u8]) {
        let mut b = Bits::new(body);
        let hsize = b.get(12);
        let vsize = b.get(12);
        b.skip(4);
        let rate_code = b.get(4) as u8;
        b.skip(18 + 1 + 10 + 1);
        let mut intra_q = DEFAULT_INTRA;
        let mut inter_q = [16u8; 64];
        if b.get(1) == 1 {
            for &z in &ZIGZAG {
                intra_q[z as usize] = (b.get(8) as u8).max(1);
            }
        }
        if b.get(1) == 1 {
            for &z in &ZIGZAG {
                inter_q[z as usize] = (b.get(8) as u8).max(1);
            }
        }
        if b.overrun() || hsize == 0 || vsize == 0 {
            return;
        }
        let rate = (1..=8)
            .contains(&rate_code)
            .then(|| Self::RATES[rate_code as usize - 1]);
        self.seq = Some(Seq {
            hsize,
            vsize,
            rate_code,
            rate,
            progressive: true,
            chroma: 1,
            mpeg2: false,
            intra_q,
            inter_q,
        });
    }

    fn extension(&mut self, body: &[u8]) {
        let mut b = Bits::new(body);
        match b.get(4) {
            1 => {
                let Some(s) = self.seq.as_mut() else { return };
                b.skip(8);
                s.progressive = b.get(1) == 1;
                s.chroma = b.get(2) as u8;
                s.hsize = (s.hsize & 0xfff) | b.get(2) << 12;
                s.vsize = (s.vsize & 0xfff) | b.get(2) << 12;
                b.skip(12 + 1 + 8 + 1);
                let (n, d) = (b.get(2), b.get(5));
                // from the sequence header's rate, so repeated extensions do not compound
                s.rate = (1..=8)
                    .contains(&s.rate_code)
                    .then(|| Self::RATES[s.rate_code as usize - 1])
                    .map(|(rn, rd)| (rn * (n + 1), rd * (d + 1)));
                s.mpeg2 = true;
            }
            3 => {
                let Some(s) = self.seq.as_mut() else { return };
                if b.get(1) == 1 {
                    for &z in &ZIGZAG {
                        s.intra_q[z as usize] = (b.get(8) as u8).max(1);
                    }
                }
                if b.get(1) == 1 {
                    for &z in &ZIGZAG {
                        s.inter_q[z as usize] = (b.get(8) as u8).max(1);
                    }
                }
            }
            8 => {
                let Some(p) = self.pic.as_mut() else { return };
                for s in 0..2 {
                    for t in 0..2 {
                        p.f_code[s][t] = b.get(4) as u8;
                    }
                }
                p.dc_prec = b.get(2) as u8;
                p.structure = b.get(2) as u8;
                p.tff = b.get(1) == 1;
                p.frame_pred_frame_dct = b.get(1) == 1;
                p.concealment = b.get(1) == 1;
                p.q_scale_type = b.get(1) == 1;
                p.intra_vlc = b.get(1) == 1;
                p.alternate_scan = b.get(1) == 1;
                b.skip(2);
                p.progressive_frame = b.get(1) == 1;
                p.ext = !b.overrun();
            }
            _ => {}
        }
    }

    fn picture_header(&mut self, body: &[u8]) {
        let mut b = Bits::new(body);
        b.skip(10);
        let ty = b.get(3) as u8;
        self.pic = Some(Pic {
            ty,
            ..Default::default()
        });
        self.began = false;
        self.skip = false;
    }

    /// The first slice of a picture: checks the headers and references, and sets up the picture
    /// buffer (a new frame, or the frame whose first field was decoded).
    fn begin_picture(&mut self) {
        self.began = true;
        self.skip = true;
        let (Some(seq), Some(pic)) = (self.seq.clone(), self.pic) else {
            self.skipped += 1;
            return;
        };
        if !seq.mpeg2
            || !pic.ext
            || seq.chroma != 1
            || !(I_TYPE..=B_TYPE).contains(&pic.ty)
            || pic.structure == 0
            || seq.hsize > MAX_SIDE
            || seq.vsize > MAX_SIDE
        {
            self.skipped += 1;
            return;
        }
        let (stride, rows) = (seq.mb_cols() * 16, seq.mb_rows() * 16);
        // a new picture size invalidates the references and a first field still in progress
        let other = |f: &Frame| f.stride != stride || f.rows != rows;
        if self.last.as_deref().is_some_and(other) || self.cur.as_ref().is_some_and(other) {
            self.cur = None;
            self.first_field = None;
            if self.held {
                let l = self.last.take();
                if let Some(l) = l {
                    self.emit(l);
                }
            }
            self.prev = None;
            self.last = None;
            self.held = false;
        }
        let is_b = pic.ty == B_TYPE;
        // the second field of the frame in progress?
        if let Some(first) = self.first_field {
            let pairs = pic.structure != FRAME
                && pic.structure != first
                && (self.cur_ty == B_TYPE) == is_b
                && self.cur.is_some();
            if pairs {
                self.first_field = None;
                self.skip = false;
                return;
            }
            self.complete_frame();
        }
        let missing = match pic.ty {
            P_TYPE => self.last.is_none(),
            B_TYPE => self.last.is_none() || (self.prev.is_none() && !self.closed_gop),
            _ => false,
        };
        if missing {
            self.skipped += 1;
            return;
        }
        let mut f = self.frame(stride, rows);
        if let Some(l) = &self.last {
            f.y.copy_from_slice(&l.y);
            f.u.copy_from_slice(&l.u);
            f.v.copy_from_slice(&l.v);
        } else {
            f.y.fill(16);
            f.u.fill(128);
            f.v.fill(128);
        }
        f.width = seq.hsize;
        f.height = seq.vsize;
        f.time = self.time;
        f.rate = seq.rate;
        f.coding_type = pic.ty;
        f.progressive = pic.progressive_frame;
        f.top_field_first = if pic.structure == FRAME {
            pic.tff
        } else {
            pic.structure == TOP
        };
        self.cur = Some(f);
        self.cur_ty = pic.ty;
        if pic.structure != FRAME {
            self.first_field = Some(pic.structure);
        }
        self.skip = false;
    }

    /// A buffer from the pool (one nobody else holds) or a new one.
    fn frame(&mut self, stride: usize, rows: usize) -> Frame {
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

    /// The slices of the current picture header are done: a frame picture or a second field
    /// completes the frame.
    fn end_picture(&mut self) {
        if !self.began {
            return;
        }
        self.began = false;
        if self.skip || self.first_field.is_some() {
            return;
        }
        self.complete_frame();
    }

    fn complete_frame(&mut self) {
        self.first_field = None;
        let Some(f) = self.cur.take() else { return };
        let f = Arc::new(f);
        self.pool.push(f.clone());
        while self.pool.len() > f.keep(POOL) {
            self.pool.remove(0);
        }
        if self.cur_ty == B_TYPE {
            self.emit(f);
            return;
        }
        if self.held
            && let Some(l) = self.last.clone()
        {
            self.emit(l);
        }
        self.prev = self.last.replace(f);
        self.held = true;
    }

    fn slice(&mut self, code: u8, body: &[u8]) -> Result<(), ()> {
        let (Some(seq), Some(pic)) = (self.seq.as_ref(), self.pic.as_ref()) else {
            return Err(());
        };
        let Some(cur) = self.cur.as_mut() else {
            return Err(());
        };
        // a sequence extension inside the picture changed the size: its slices do not fit
        if cur.stride != seq.mb_cols() * 16 || cur.rows != seq.mb_rows() * 16 {
            return Err(());
        }
        let mbw = seq.mb_cols();
        let mbh = if pic.structure == FRAME {
            seq.mb_rows()
        } else {
            seq.mb_rows() / 2
        };
        let last = self.last.as_deref();
        let prev = self.prev.as_deref().or(last);
        let second_field = pic.structure != FRAME && self.first_field.is_none();
        let mut ctx = Ctx {
            seq,
            pic,
            cur,
            prev,
            last,
            second_field,
            mbw,
            mbh,
        };
        ctx.slice(code, body)
    }
}

/// The IDCT basis: c[u][x] = C(u)/2 cos((2x+1)u pi/16).
fn idct_basis() -> &'static [[f32; 8]; 8] {
    static B: std::sync::OnceLock<[[f32; 8]; 8]> = std::sync::OnceLock::new();
    B.get_or_init(|| {
        let mut c = [[0f32; 8]; 8];
        for (u, row) in c.iter_mut().enumerate() {
            for (x, v) in row.iter_mut().enumerate() {
                let cu = if u == 0 {
                    std::f64::consts::FRAC_1_SQRT_2
                } else {
                    1.0
                };
                *v = (cu / 2.0
                    * ((2 * x + 1) as f64 * u as f64 * std::f64::consts::PI / 16.0).cos())
                    as f32;
            }
        }
        c
    })
}

/// The 8x8 inverse DCT (Annex A accuracy), rounded and clipped to -256..=255.
pub fn idct(f: &[i32; 64], out: &mut [i32; 64]) {
    let c = idct_basis();
    let mut tmp = [[0f32; 8]; 8];
    for v in 0..8 {
        let row = &f[v * 8..v * 8 + 8];
        if row.iter().all(|&x| x == 0) {
            continue;
        }
        for x in 0..8 {
            let mut s = 0f32;
            for u in 0..8 {
                s += c[u][x] * row[u] as f32;
            }
            tmp[v][x] = s;
        }
    }
    for y in 0..8 {
        for x in 0..8 {
            let mut s = 0f32;
            for v in 0..8 {
                s += c[v][y] * tmp[v][x];
            }
            out[y * 8 + x] = (s.round() as i32).clamp(-256, 255);
        }
    }
}

/// A plane seen as a frame or as one of its fields.
#[derive(Clone, Copy)]
struct View<'a> {
    d: &'a [u8],
    off: usize,
    stride: usize,
    w: i32,
    h: i32,
}

impl<'a> View<'a> {
    fn of(d: &'a [u8], stride: usize, rows: usize, field: Option<u8>) -> View<'a> {
        match field {
            None => View {
                d,
                off: 0,
                stride,
                w: stride as i32,
                h: rows as i32,
            },
            Some(p) => View {
                d,
                off: p as usize * stride,
                stride: stride * 2,
                w: stride as i32,
                h: (rows / 2) as i32,
            },
        }
    }
}

/// Half-sample prediction of a w x h block at (x, y) displaced by (mvx, mvy) half samples
/// (7.6.4), written to (or averaged into, 7.6.7) dst.
#[allow(
    clippy::too_many_arguments,
    reason = "mirrors the spec routine signature"
)]
fn mc(
    v: View,
    dst: &mut [u8],
    doff: usize,
    dstride: usize,
    x: i32,
    y: i32,
    w: usize,
    h: usize,
    mvx: i32,
    mvy: i32,
    avg: bool,
) {
    let (ix, iy) = (x + (mvx >> 1), y + (mvy >> 1));
    let (hx, hy) = ((mvx & 1) as usize, (mvy & 1) as usize);
    let mut t = [0u8; 17 * 17];
    let (tw, th) = (w + hx, h + hy);
    let inside = ix >= 0 && iy >= 0 && ix + tw as i32 <= v.w && iy + th as i32 <= v.h;
    for r in 0..th {
        let yy = (iy + r as i32).clamp(0, v.h - 1) as usize;
        let base = v.off + yy * v.stride;
        if inside {
            let s = base + ix as usize;
            t[r * 17..r * 17 + tw].copy_from_slice(&v.d[s..s + tw]);
        } else {
            for c in 0..tw {
                let xx = (ix + c as i32).clamp(0, v.w - 1) as usize;
                t[r * 17 + c] = v.d[base + xx];
            }
        }
    }
    for r in 0..h {
        let drow = &mut dst[doff + r * dstride..doff + r * dstride + w];
        let a = &t[r * 17..];
        let b = &t[(r + hy) * 17..];
        for c in 0..w {
            let p = match (hx, hy) {
                (0, 0) => a[c] as u32,
                (1, 0) => (a[c] as u32 + a[c + 1] as u32 + 1) >> 1,
                (0, _) => (a[c] as u32 + b[c] as u32 + 1) >> 1,
                _ => (a[c] as u32 + a[c + 1] as u32 + b[c] as u32 + b[c + 1] as u32 + 2) >> 2,
            };
            drow[c] = if avg {
                ((drow[c] as u32 + p + 1) >> 1) as u8
            } else {
                p as u8
            };
        }
    }
}

/// A macroblock's samples: luma 16x16, chroma 8x8 each, rows in picture order.
struct Mb {
    y: [u8; 256],
    u: [u8; 64],
    v: [u8; 64],
}

impl Ctx<'_> {
    fn field_pic(&self) -> bool {
        self.pic.structure != FRAME
    }
    fn parity(&self) -> u8 {
        (self.pic.structure == BOTTOM) as u8
    }

    fn src(&self, s: Src) -> &Frame {
        match s {
            Src::Cur => self.cur,
            Src::Prev => self.prev.unwrap_or(self.cur),
            Src::Last => self.last.unwrap_or(self.cur),
        }
    }

    /// The reference frame direction s reads; for a field picture also the field it selects.
    fn reference(&self, s: usize, field: u8) -> Src {
        if self.pic.ty == B_TYPE {
            return if s == 0 { Src::Prev } else { Src::Last };
        }
        if self.field_pic() && self.second_field && field != self.parity() {
            return Src::Cur;
        }
        Src::Last
    }

    fn slice(&mut self, code: u8, body: &[u8]) -> Result<(), ()> {
        let t = tables();
        let mut b = Bits::new(body);
        let mut row = code as usize - 1;
        if self.seq.vsize > 2800 {
            row += (b.get(3) as usize) << 7;
        }
        let qcode = b.get(5) as usize;
        if b.peek(1) == 1 {
            b.skip(9);
            while b.peek(1) == 1 {
                b.skip(9);
                if b.overrun() {
                    return Err(());
                }
            }
        }
        b.skip(1);
        if row >= self.mbh || qcode == 0 {
            return Err(());
        }
        let reset_dc = 1 << (7 + self.pic.dc_prec);
        let mut st = SliceState {
            qscale: self.qscale(qcode),
            dc: [reset_dc; 3],
            pmv: [[[0; 2]; 2]; 2],
            last: Motion::default(),
            last_intra: true,
        };
        let total = self.mbw * self.mbh;
        let mut addr = row * self.mbw;
        let mut first = true;
        loop {
            let mut inc = 0usize;
            loop {
                let v = b.vlc(&t.mba)?;
                if v == MBA_ESCAPE {
                    inc += 33;
                    if inc > total {
                        return Err(());
                    }
                    continue;
                }
                inc += v as usize;
                break;
            }
            if first {
                addr += inc - 1;
                first = false;
            } else {
                for k in 1..inc {
                    if addr + k >= total {
                        return Err(());
                    }
                    self.skipped_mb(&mut st, addr + k, reset_dc)?;
                }
                addr += inc;
            }
            if addr >= total {
                return Err(());
            }
            self.macroblock(&mut b, &mut st, addr, reset_dc)?;
            if b.overrun() {
                return Err(());
            }
            if b.peek(23) == 0 {
                return Ok(());
            }
        }
    }

    fn qscale(&self, code: usize) -> i32 {
        if self.pic.q_scale_type {
            NONLINEAR_Q[code] as i32
        } else {
            2 * code as i32
        }
    }

    fn skipped_mb(&mut self, st: &mut SliceState, addr: usize, reset_dc: i32) -> Result<(), ()> {
        st.dc = [reset_dc; 3];
        let m = match self.pic.ty {
            P_TYPE => {
                st.pmv = [[[0; 2]; 2]; 2];
                let p = self.parity();
                Motion {
                    fwd: true,
                    kind: if self.field_pic() {
                        Kind::Field
                    } else {
                        Kind::Frame
                    },
                    fs: [[p; 2]; 2],
                    ..Default::default()
                }
            }
            // the previous macroblock's directions, frame-based (field-based in a field picture,
            // from the same parity) with the predictors as vectors (7.6.6), the same as the
            // previous vectors whenever that macroblock was frame/field-predicted with one
            // vector
            B_TYPE if !st.last_intra => {
                let p = self.parity();
                let mut mv = [[[0; 2]; 2]; 2];
                mv[0] = st.pmv[0];
                Motion {
                    fwd: st.last.fwd,
                    bwd: st.last.bwd,
                    kind: if self.field_pic() {
                        Kind::Field
                    } else {
                        Kind::Frame
                    },
                    mv,
                    fs: [[p; 2]; 2],
                    dmv: [0; 2],
                }
            }
            _ => return Err(()),
        };
        let mut mb = Mb {
            y: [0; 256],
            u: [0; 64],
            v: [0; 64],
        };
        self.predict(&m, addr, &mut mb);
        self.store(addr, &mb);
        Ok(())
    }

    fn motion_code(b: &mut Bits, t: &Tables) -> Result<i32, ()> {
        let v = b.vlc(&t.motion)? as i32;
        Ok(if v != 0 && b.get(1) == 1 { -v } else { v })
    }

    fn motion_vectors(
        &self,
        b: &mut Bits,
        st: &mut SliceState,
        m: &mut Motion,
        s: usize,
    ) -> Result<(), ()> {
        let t = tables();
        let frame_pic = !self.field_pic();
        let (count, field_format, dual) = match m.kind {
            Kind::Frame => (1, false, false),
            Kind::FieldInFrame => (2, true, false),
            Kind::DualFrame => (1, true, true),
            Kind::Field => (1, true, false),
            Kind::Field16x8 => (2, true, false),
            Kind::DualField => (1, true, true),
        };
        for r in 0..count {
            if count == 2 || (field_format && !dual) {
                m.fs[r][s] = b.get(1) as u8;
            }
            for c in 0..2 {
                let fc = self.pic.f_code[s][c] as i32;
                if !(1..=9).contains(&fc) {
                    return Err(());
                }
                let code = Self::motion_code(b, t)?;
                let r_size = fc - 1;
                let f = 1 << r_size;
                let delta = if f == 1 || code == 0 {
                    code
                } else {
                    let residual = b.get(r_size as u32) as i32;
                    let d = (code.abs() - 1) * f + residual + 1;
                    if code < 0 { -d } else { d }
                };
                if dual {
                    m.dmv[c] = match b.peek(2) {
                        0b10 => {
                            b.skip(2);
                            1
                        }
                        0b11 => {
                            b.skip(2);
                            -1
                        }
                        _ => {
                            b.skip(1);
                            0
                        }
                    };
                }
                let halve = field_format && c == 1 && frame_pic;
                let pred = if halve {
                    st.pmv[r][s][c] >> 1
                } else {
                    st.pmv[r][s][c]
                };
                let (low, high, range) = (-16 * f, 16 * f - 1, 32 * f);
                let mut v = pred + delta;
                if v < low {
                    v += range;
                }
                if v > high {
                    v -= range;
                }
                st.pmv[r][s][c] = if halve { v * 2 } else { v };
                m.mv[r][s][c] = v;
            }
        }
        if count == 1 {
            st.pmv[1][s] = st.pmv[0][s];
        }
        Ok(())
    }

    fn macroblock(
        &mut self,
        b: &mut Bits,
        st: &mut SliceState,
        addr: usize,
        reset_dc: i32,
    ) -> Result<(), ()> {
        let t = tables();
        let ty = b.vlc(&t.mbtype[self.pic.ty as usize - 1])?;
        let intra = ty & MB_INTRA != 0;
        let mut m = Motion {
            fwd: ty & MB_FWD != 0,
            bwd: ty & MB_BWD != 0,
            ..Default::default()
        };
        let frame_pic = !self.field_pic();
        if m.fwd || m.bwd {
            let code = if frame_pic && self.pic.frame_pred_frame_dct {
                2
            } else {
                b.get(2)
            };
            m.kind = match (frame_pic, code) {
                (true, 1) => Kind::FieldInFrame,
                (true, 2) => Kind::Frame,
                (true, 3) => Kind::DualFrame,
                (false, 1) => Kind::Field,
                (false, 2) => Kind::Field16x8,
                (false, 3) => Kind::DualField,
                _ => return Err(()),
            };
            if matches!(m.kind, Kind::DualFrame | Kind::DualField)
                && (self.pic.ty != P_TYPE || m.bwd)
            {
                return Err(());
            }
        } else if intra && self.pic.concealment {
            m.kind = if frame_pic { Kind::Frame } else { Kind::Field };
        }
        let pattern = ty & MB_PATTERN != 0;
        let field_dct =
            frame_pic && !self.pic.frame_pred_frame_dct && (intra || pattern) && b.get(1) == 1;
        if ty & MB_QUANT != 0 {
            let q = b.get(5) as usize;
            if q == 0 {
                return Err(());
            }
            st.qscale = self.qscale(q);
        }
        if m.fwd || (intra && self.pic.concealment) {
            self.motion_vectors(b, st, &mut m, 0)?;
        }
        if m.bwd {
            self.motion_vectors(b, st, &mut m, 1)?;
        }
        if intra && self.pic.concealment {
            b.skip(1);
        }
        let cbp = if pattern {
            b.vlc(&t.cbp)? as u32
        } else if intra {
            63
        } else {
            0
        };
        let mut mb = Mb {
            y: [0; 256],
            u: [0; 64],
            v: [0; 64],
        };
        if intra {
            if !self.pic.concealment {
                st.pmv = [[[0; 2]; 2]; 2];
            }
        } else {
            st.dc = [reset_dc; 3];
            if self.pic.ty == P_TYPE && !m.fwd {
                st.pmv = [[[0; 2]; 2]; 2];
                let p = self.parity();
                m = Motion {
                    fwd: true,
                    kind: if frame_pic { Kind::Frame } else { Kind::Field },
                    fs: [[p; 2]; 2],
                    ..Default::default()
                };
            }
            self.predict(&m, addr, &mut mb);
        }
        let scan = if self.pic.alternate_scan {
            &ALTERNATE
        } else {
            &ZIGZAG
        };
        for blk in 0..6 {
            if cbp & (32 >> blk) == 0 {
                continue;
            }
            let mut f = [0i32; 64];
            if intra {
                self.intra_block(b, st, blk, scan, &mut f)?;
            } else {
                self.inter_block(b, st, scan, &mut f)?;
            }
            let mut res = [0i32; 64];
            idct(&f, &mut res);
            let (plane, off, stride): (&mut [u8], usize, usize) = match blk {
                0..=3 => {
                    let (bx, by) = (8 * (blk & 1), blk >> 1);
                    if field_dct {
                        (&mut mb.y[..], by * 16 + bx, 32)
                    } else {
                        (&mut mb.y[..], by * 8 * 16 + bx, 16)
                    }
                }
                4 => (&mut mb.u[..], 0, 8),
                _ => (&mut mb.v[..], 0, 8),
            };
            for r in 0..8 {
                for c in 0..8 {
                    let p = &mut plane[off + r * stride + c];
                    let base = if intra { 0 } else { *p as i32 };
                    *p = (base + res[r * 8 + c]).clamp(0, 255) as u8;
                }
            }
        }
        self.store(addr, &mb);
        st.last = m;
        st.last_intra = intra;
        Ok(())
    }

    fn intra_block(
        &self,
        b: &mut Bits,
        st: &mut SliceState,
        blk: usize,
        scan: &[u8; 64],
        f: &mut [i32; 64],
    ) -> Result<(), ()> {
        let t = tables();
        let cc = if blk < 4 { 0 } else { blk - 3 };
        let size = b.vlc(&t.dc[(cc > 0) as usize])? as u32;
        let diff = if size == 0 {
            0
        } else {
            let v = b.get(size) as i32;
            if v >> (size - 1) == 0 {
                v - (1 << size) + 1
            } else {
                v
            }
        };
        // the predictor's legal range (7.2.1): a stream beyond it is clamped, never overflowed
        st.dc[cc] = (st.dc[cc] + diff).clamp(0, (1 << (8 + self.pic.dc_prec)) - 1);
        let mut sum = st.dc[cc] * (8 >> self.pic.dc_prec);
        f[0] = sum;
        let w = &self.seq.intra_q;
        let vlc = &t.dct[self.pic.intra_vlc as usize];
        let mut idx = 0usize;
        loop {
            let v = b.vlc(vlc)?;
            let (run, level) = match v {
                EOB => break,
                ESCAPE => {
                    let run = b.get(6) as usize;
                    let l = ((b.get(12) as i32) << 20) >> 20;
                    if l == 0 {
                        return Err(());
                    }
                    (run, l)
                }
                _ => {
                    let l = (v & 0xff) as i32;
                    ((v >> 8) as usize, if b.get(1) == 1 { -l } else { l })
                }
            };
            idx += run + 1;
            if idx > 63 {
                return Err(());
            }
            let pos = scan[idx] as usize;
            let val = (2 * level * w[pos] as i32 * st.qscale / 32).clamp(-2048, 2047);
            f[pos] = val;
            sum += val;
        }
        if sum & 1 == 0 {
            f[63] ^= 1;
        }
        Ok(())
    }

    fn inter_block(
        &self,
        b: &mut Bits,
        st: &SliceState,
        scan: &[u8; 64],
        f: &mut [i32; 64],
    ) -> Result<(), ()> {
        let t = tables();
        let w = &self.seq.inter_q;
        let mut idx = usize::MAX;
        let mut sum = 0i32;
        let mut first = true;
        loop {
            let (run, level) = if first && b.peek(1) == 1 {
                b.skip(1);
                (0, if b.get(1) == 1 { -1 } else { 1 })
            } else {
                match b.vlc(&t.dct[0])? {
                    EOB => break,
                    ESCAPE => {
                        let run = b.get(6) as usize;
                        let l = ((b.get(12) as i32) << 20) >> 20;
                        if l == 0 {
                            return Err(());
                        }
                        (run, l)
                    }
                    v => {
                        let l = (v & 0xff) as i32;
                        ((v >> 8) as usize, if b.get(1) == 1 { -l } else { l })
                    }
                }
            };
            first = false;
            idx = idx.wrapping_add(run + 1);
            if idx > 63 {
                return Err(());
            }
            let pos = scan[idx] as usize;
            let val =
                ((2 * level + level.signum()) * w[pos] as i32 * st.qscale / 32).clamp(-2048, 2047);
            f[pos] = val;
            sum += val;
        }
        if sum & 1 == 0 {
            f[63] ^= 1;
        }
        Ok(())
    }

    /// Dual-prime derived vector (7.6.3.6) for predicting a field of parity pred from the
    /// opposite parity, in a frame picture (pred 0 top, 1 bottom) or a field picture.
    fn dual_vector(&self, mv: [i32; 2], dmv: [i32; 2], pred: u8) -> [i32; 2] {
        let m = if self.field_pic() || (pred == 0) == self.pic.tff {
            1
        } else {
            3
        };
        let e = if pred == 0 { -1 } else { 1 };
        let half = |x: i32| (x + (x > 0) as i32) >> 1;
        [half(mv[0] * m) + dmv[0], half(mv[1] * m) + e + dmv[1]]
    }

    /// Writes (or averages, avg) one prediction of the macroblock from a source frame/field.
    #[allow(
        clippy::too_many_arguments,
        reason = "mirrors the spec routine signature"
    )]
    fn pred_part(
        &self,
        src: Src,
        field: Option<u8>,
        mb: &mut Mb,
        (lx, ly): (i32, i32),
        (w, h): (usize, usize),
        doff_rows: usize,
        dstride_mul: usize,
        mv: [i32; 2],
        avg: bool,
    ) {
        let f = self.src(src);
        let cs = f.cstride();
        let vy = View::of(&f.y, f.stride, f.rows, field);
        mc(
            vy,
            &mut mb.y,
            doff_rows * 16,
            16 * dstride_mul,
            lx,
            ly,
            w,
            h,
            mv[0],
            mv[1],
            avg,
        );
        let (cmx, cmy) = (mv[0] / 2, mv[1] / 2);
        for (plane, dst) in [(&f.u, &mut mb.u), (&f.v, &mut mb.v)] {
            let vc = View::of(plane, cs, f.rows / 2, field);
            mc(
                vc,
                dst,
                if dstride_mul == 2 {
                    doff_rows * 8
                } else {
                    doff_rows / 2 * 8
                },
                8 * dstride_mul,
                lx / 2,
                ly / 2,
                w / 2,
                h / 2,
                cmx,
                cmy,
                avg,
            );
        }
    }

    fn predict(&self, m: &Motion, addr: usize, mb: &mut Mb) {
        let (mbx, mby) = ((addr % self.mbw) as i32, (addr / self.mbw) as i32);
        let mut avg = false;
        for s in 0..2 {
            if !(if s == 0 { m.fwd } else { m.bwd }) {
                continue;
            }
            match m.kind {
                Kind::Frame => self.pred_part(
                    self.reference(s, 0),
                    None,
                    mb,
                    (16 * mbx, 16 * mby),
                    (16, 16),
                    0,
                    1,
                    m.mv[0][s],
                    avg,
                ),
                Kind::FieldInFrame => {
                    for fld in 0..2 {
                        self.pred_part(
                            self.reference(s, 0),
                            Some(m.fs[fld][s]),
                            mb,
                            (16 * mbx, 8 * mby),
                            (16, 8),
                            fld,
                            2,
                            m.mv[fld][s],
                            avg,
                        );
                    }
                }
                Kind::DualFrame => {
                    for fld in 0..2u8 {
                        let pos = (16 * mbx, 8 * mby);
                        let r = fld as usize;
                        self.pred_part(
                            Src::Last,
                            Some(fld),
                            mb,
                            pos,
                            (16, 8),
                            r,
                            2,
                            m.mv[0][0],
                            false,
                        );
                        let d = self.dual_vector(m.mv[0][0], m.dmv, fld);
                        self.pred_part(Src::Last, Some(1 - fld), mb, pos, (16, 8), r, 2, d, true);
                    }
                }
                Kind::Field => {
                    let fs = m.fs[0][s];
                    self.pred_part(
                        self.reference(s, fs),
                        Some(fs),
                        mb,
                        (16 * mbx, 16 * mby),
                        (16, 16),
                        0,
                        1,
                        m.mv[0][s],
                        avg,
                    );
                }
                Kind::Field16x8 => {
                    for half in 0..2 {
                        let fs = m.fs[half][s];
                        self.pred_part(
                            self.reference(s, fs),
                            Some(fs),
                            mb,
                            (16 * mbx, 16 * mby + 8 * half as i32),
                            (16, 8),
                            8 * half,
                            1,
                            m.mv[half][s],
                            avg,
                        );
                    }
                }
                Kind::DualField => {
                    let p = self.parity();
                    let pos = (16 * mbx, 16 * mby);
                    self.pred_part(
                        Src::Last,
                        Some(p),
                        mb,
                        pos,
                        (16, 16),
                        0,
                        1,
                        m.mv[0][0],
                        false,
                    );
                    let d = self.dual_vector(m.mv[0][0], m.dmv, p);
                    let opp = self.reference(0, 1 - p);
                    self.pred_part(opp, Some(1 - p), mb, pos, (16, 16), 0, 1, d, true);
                }
            }
            avg = true;
        }
    }

    /// Writes the macroblock into the picture (a field picture's rows go to its field).
    fn store(&mut self, addr: usize, mb: &Mb) {
        let (mbx, mby) = (addr % self.mbw, addr / self.mbw);
        let field = self.field_pic();
        let p = self.parity() as usize;
        let f = &mut *self.cur;
        let (s, cs) = (f.stride, f.cstride());
        let line = |r: usize, base: usize| if field { 2 * (base + r) + p } else { base + r };
        for r in 0..16 {
            let o = line(r, 16 * mby) * s + 16 * mbx;
            f.y[o..o + 16].copy_from_slice(&mb.y[r * 16..r * 16 + 16]);
        }
        for r in 0..8 {
            let o = line(r, 8 * mby) * cs + 8 * mbx;
            f.u[o..o + 8].copy_from_slice(&mb.u[r * 8..r * 8 + 8]);
            f.v[o..o + 8].copy_from_slice(&mb.v[r * 8..r * 8 + 8]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idct_of_dc_is_flat() {
        let mut f = [0i32; 64];
        f[0] = 1024;
        let mut o = [0i32; 64];
        idct(&f, &mut o);
        assert!(o.iter().all(|&v| v == 128));
    }

    #[test]
    fn garbage_never_panics() {
        let mut d = Mpeg2Decoder::new();
        let mut x = 0x1234_5678u32;
        for n in 0..2000u32 {
            let mut buf = vec![
                0, 0, 1, 0xb3, 0x16, 0x00, 0xf0, 0x13, 0xff, 0xff, 0xe0, 0x18,
            ];
            buf.extend_from_slice(&[0, 0, 1, 0xb5, 0x14, 0x8a, 0, 1, 0, 0]);
            buf.extend_from_slice(&[0, 0, 1, 0, 0, ((n % 3 + 1) << 3) as u8, 0xff, 0xf8]);
            buf.extend_from_slice(&[0, 0, 1, 0xb5, 0x8f, 0xff, 0xf3, 0x41, 0x80]);
            for k in 0..(n % 5 + 1) {
                buf.extend_from_slice(&[0, 0, 1, (k + 1) as u8]);
                for _ in 0..(n % 97 + 3) {
                    x ^= x << 13;
                    x ^= x >> 17;
                    x ^= x << 5;
                    buf.push((x >> 8) as u8 | 1);
                }
            }
            d.push(&buf, None);
            while d.pop().is_some() {}
        }
        d.drain();
    }
}

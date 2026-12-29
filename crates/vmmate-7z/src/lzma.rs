//! LZMA and LZMA2 decoders (streaming `Read` adapters).
//!
//! The dictionary is a circular window of `min(dict_size, unpack_size)` bytes, so memory is
//! bounded by what the stream can actually reference; output is produced incrementally.
//! Every match distance is validated against the bytes actually present in the window.

use std::io::{self, Read};

use crate::corrupt;
use crate::inbuf::InBuf;

const NUM_STATES: usize = 12;
const POS_STATES_MAX: usize = 16;
const BIT_MODEL_TOTAL: u32 = 1 << 11;
const MOVE_BITS: u32 = 5;
const PROB_INIT: u16 = (BIT_MODEL_TOTAL / 2) as u16;
const END_POS_MODEL_INDEX: u32 = 14;
const NUM_FULL_DISTANCES: usize = 128;
const MATCH_MIN_LEN: usize = 2;

/// Range decoder state (LZMA and BCJ2 share it).
pub(crate) struct Rc {
    range: u32,
    code: u32,
}

impl Rc {
    /// LZMA-style init: 5 bytes, first must be 0.
    pub(crate) fn init<R: Read>(inb: &mut InBuf<R>, strict_first: bool) -> io::Result<Rc> {
        let b0 = inb.byte();
        let mut code = 0u32;
        for _ in 0..4 {
            code = (code << 8) | inb.byte() as u32;
        }
        inb.check("range coder init")?;
        if strict_first && b0 != 0 {
            return Err(corrupt("range coder: first byte is not zero"));
        }
        if code == 0xFFFF_FFFF {
            return Err(corrupt("range coder: bad initial code"));
        }
        Ok(Rc {
            range: 0xFFFF_FFFF,
            code,
        })
    }

    #[inline(always)]
    fn normalize<R: Read>(&mut self, inb: &mut InBuf<R>) {
        if self.range < (1 << 24) {
            self.range <<= 8;
            self.code = (self.code << 8) | inb.byte() as u32;
        }
    }

    #[inline(always)]
    pub(crate) fn bit<R: Read>(&mut self, p: &mut u16, inb: &mut InBuf<R>) -> u32 {
        let prob = *p as u32;
        let bound = (self.range >> 11) * prob;
        let r = if self.code < bound {
            self.range = bound;
            *p = (prob + ((BIT_MODEL_TOTAL - prob) >> MOVE_BITS)) as u16;
            0
        } else {
            self.range -= bound;
            self.code -= bound;
            *p = (prob - (prob >> MOVE_BITS)) as u16;
            1
        };
        self.normalize(inb);
        r
    }

    #[inline(always)]
    fn bittree<R: Read>(&mut self, probs: &mut [u16], nbits: u32, inb: &mut InBuf<R>) -> u32 {
        let mut m = 1usize;
        for _ in 0..nbits {
            m = (m << 1) | self.bit(&mut probs[m], inb) as usize;
        }
        (m - (1usize << nbits)) as u32
    }

    #[inline(always)]
    fn bittree_rev<R: Read>(&mut self, probs: &mut [u16], nbits: u32, inb: &mut InBuf<R>) -> u32 {
        let mut m = 1usize;
        let mut sym = 0u32;
        for i in 0..nbits {
            let bit = self.bit(&mut probs[m], inb);
            m = (m << 1) | bit as usize;
            sym |= bit << i;
        }
        sym
    }

    fn direct<R: Read>(&mut self, nbits: u32, inb: &mut InBuf<R>) -> u32 {
        let mut res = 0u32;
        for _ in 0..nbits {
            self.range >>= 1;
            let t = if self.code >= self.range {
                self.code -= self.range;
                1
            } else {
                0
            };
            res = (res << 1) | t;
            self.normalize(inb);
        }
        res
    }

    pub(crate) fn is_finished_ok(&self) -> bool {
        self.code == 0
    }
}

/// Circular dictionary window.
pub(crate) struct Window {
    buf: Vec<u8>,
    pos: usize,
    /// Bytes written since the last dictionary reset (saturating at the window size is
    /// not needed: comparisons use `min(valid, cap)`).
    valid: u64,
    /// Bytes written in total (position for pos_state / literal contexts).
    total: u64,
}

impl Window {
    fn new(cap: usize) -> Window {
        Window {
            buf: vec![0u8; cap.max(1)],
            pos: 0,
            valid: 0,
            total: 0,
        }
    }

    #[inline(always)]
    fn cap(&self) -> usize {
        self.buf.len()
    }

    #[inline(always)]
    fn has_dist(&self, dist: u32) -> bool {
        (dist as u64) < self.valid && (dist as usize) < self.buf.len()
    }

    #[inline(always)]
    fn get(&self, dist: u32) -> u8 {
        // Caller guarantees dist < cap.
        let d = dist as usize + 1;
        let idx = if self.pos >= d {
            self.pos - d
        } else {
            self.pos + self.buf.len() - d
        };
        self.buf[idx]
    }

    #[inline(always)]
    fn last_byte(&self) -> u8 {
        if self.valid == 0 {
            0
        } else if self.pos == 0 {
            self.buf[self.buf.len() - 1]
        } else {
            self.buf[self.pos - 1]
        }
    }

    #[inline(always)]
    fn put(&mut self, b: u8) {
        self.buf[self.pos] = b;
        self.pos += 1;
        self.valid += 1;
        self.total += 1;
    }

    /// Copy `n` bytes from distance `dist` (0-based). `n <= cap - pos`, `dist < cap`.
    #[inline(always)]
    fn copy_match(&mut self, dist: u32, n: usize) {
        let cap = self.buf.len();
        let d = dist as usize + 1;
        let pos = self.pos;
        if pos >= d && n <= d {
            self.buf.copy_within(pos - d..pos - d + n, pos);
        } else {
            let mut src = if pos >= d { pos - d } else { pos + cap - d };
            let out = &mut self.buf[..];
            for i in pos..pos + n {
                out[i] = out[src];
                src += 1;
                if src == cap {
                    src = 0;
                }
            }
        }
        self.pos += n;
        self.valid += n as u64;
        self.total += n as u64;
    }

    fn reset(&mut self) {
        self.pos = 0;
        self.valid = 0;
        self.total = 0;
    }
}

#[derive(Clone)]
struct LenDec {
    choice: u16,
    choice2: u16,
    low: [[u16; 8]; POS_STATES_MAX],
    mid: [[u16; 8]; POS_STATES_MAX],
    high: [u16; 256],
}

impl LenDec {
    fn new() -> LenDec {
        LenDec {
            choice: PROB_INIT,
            choice2: PROB_INIT,
            low: [[PROB_INIT; 8]; POS_STATES_MAX],
            mid: [[PROB_INIT; 8]; POS_STATES_MAX],
            high: [PROB_INIT; 256],
        }
    }

    #[inline(always)]
    fn decode<R: Read>(&mut self, rc: &mut Rc, inb: &mut InBuf<R>, ps: usize) -> u32 {
        if rc.bit(&mut self.choice, inb) == 0 {
            rc.bittree(&mut self.low[ps], 3, inb)
        } else if rc.bit(&mut self.choice2, inb) == 0 {
            8 + rc.bittree(&mut self.mid[ps], 3, inb)
        } else {
            16 + rc.bittree(&mut self.high, 8, inb)
        }
    }
}

/// lc/lp/pb literal-and-position parameters.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Props {
    pub lc: u32,
    pub lp: u32,
    pub pb: u32,
}

impl Props {
    pub(crate) fn from_byte(b: u8) -> io::Result<Props> {
        if b >= 9 * 5 * 5 {
            return Err(corrupt("LZMA: invalid lc/lp/pb byte"));
        }
        let b = b as u32;
        Ok(Props {
            lc: b % 9,
            lp: (b / 9) % 5,
            pb: b / 45,
        })
    }
}

/// The LZMA symbol decoder (probability model + state); input and window are separate so
/// LZMA2 can reuse them across chunks.
pub(crate) struct LzmaDec {
    props: Props,
    lp_mask: u32,
    pb_mask: u32,
    is_match: [u16; NUM_STATES * POS_STATES_MAX],
    is_rep: [u16; NUM_STATES],
    is_rep0: [u16; NUM_STATES],
    is_rep1: [u16; NUM_STATES],
    is_rep2: [u16; NUM_STATES],
    is_rep0_long: [u16; NUM_STATES * POS_STATES_MAX],
    pos_slot: [[u16; 64]; 4],
    pos_special: [u16; 1 + NUM_FULL_DISTANCES - END_POS_MODEL_INDEX as usize],
    align: [u16; 16],
    len: LenDec,
    rep_len: LenDec,
    literal: Vec<u16>,
    state: usize,
    reps: [u32; 4],
    /// Remaining bytes of a match interrupted by the output limit.
    rem_len: usize,
    /// End-of-stream marker seen.
    pub(crate) ended: bool,
}

impl LzmaDec {
    pub(crate) fn new(props: Props) -> LzmaDec {
        let mut d = LzmaDec {
            props,
            lp_mask: 0,
            pb_mask: 0,
            is_match: [PROB_INIT; NUM_STATES * POS_STATES_MAX],
            is_rep: [PROB_INIT; NUM_STATES],
            is_rep0: [PROB_INIT; NUM_STATES],
            is_rep1: [PROB_INIT; NUM_STATES],
            is_rep2: [PROB_INIT; NUM_STATES],
            is_rep0_long: [PROB_INIT; NUM_STATES * POS_STATES_MAX],
            pos_slot: [[PROB_INIT; 64]; 4],
            pos_special: [PROB_INIT; 1 + NUM_FULL_DISTANCES - END_POS_MODEL_INDEX as usize],
            align: [PROB_INIT; 16],
            len: LenDec::new(),
            rep_len: LenDec::new(),
            literal: Vec::new(),
            state: 0,
            reps: [0; 4],
            rem_len: 0,
            ended: false,
        };
        d.reset(props);
        d
    }

    /// Reset probabilities and state, optionally with new lc/lp/pb.
    pub(crate) fn reset(&mut self, props: Props) {
        self.props = props;
        self.lp_mask = (1u32 << props.lp) - 1;
        self.pb_mask = (1u32 << props.pb) - 1;
        self.is_match.fill(PROB_INIT);
        self.is_rep.fill(PROB_INIT);
        self.is_rep0.fill(PROB_INIT);
        self.is_rep1.fill(PROB_INIT);
        self.is_rep2.fill(PROB_INIT);
        self.is_rep0_long.fill(PROB_INIT);
        for t in &mut self.pos_slot {
            t.fill(PROB_INIT);
        }
        self.pos_special.fill(PROB_INIT);
        self.align.fill(PROB_INIT);
        self.len = LenDec::new();
        self.rep_len = LenDec::new();
        let n = 0x300usize << (props.lc + props.lp);
        self.literal.clear();
        self.literal.resize(n, PROB_INIT);
        self.state = 0;
        self.reps = [0; 4];
        self.rem_len = 0;
        self.ended = false;
    }

    /// Decode until `w.pos == limit` (limit <= w.cap()), the end marker, or corruption.
    fn decode<R: Read>(
        &mut self,
        rc: &mut Rc,
        inb: &mut InBuf<R>,
        w: &mut Window,
        limit: usize,
    ) -> io::Result<()> {
        if self.rem_len > 0 {
            let n = self.rem_len.min(limit - w.pos);
            w.copy_match(self.reps[0], n);
            self.rem_len -= n;
        }
        let lc = self.props.lc;
        while w.pos < limit {
            if inb.is_overrun() {
                return inb.check("LZMA");
            }
            let pos_state = (w.total as u32 & self.pb_mask) as usize;
            let st = self.state;
            if rc.bit(&mut self.is_match[st * POS_STATES_MAX + pos_state], inb) == 0 {
                let prev = w.last_byte() as u32;
                let lit_state = (((w.total as u32) & self.lp_mask) << lc) + (prev >> (8 - lc));
                let base = 0x300 * lit_state as usize;
                let probs = &mut self.literal[base..base + 0x300];
                let mut sym: u32 = 1;
                if st >= 7 {
                    let mut mb = w.get(self.reps[0]) as u32;
                    loop {
                        let match_bit = (mb >> 7) & 1;
                        mb <<= 1;
                        let bit =
                            rc.bit(&mut probs[(0x100 + (match_bit << 8) + sym) as usize], inb);
                        sym = (sym << 1) | bit;
                        if match_bit != bit || sym >= 0x100 {
                            break;
                        }
                    }
                }
                while sym < 0x100 {
                    sym = (sym << 1) | rc.bit(&mut probs[sym as usize], inb);
                }
                w.put(sym as u8);
                self.state = if st < 4 {
                    0
                } else if st < 10 {
                    st - 3
                } else {
                    st - 6
                };
                continue;
            }
            let len;
            if rc.bit(&mut self.is_rep[st], inb) == 0 {
                len = self.len.decode(rc, inb, pos_state);
                self.state = if st < 7 { 7 } else { 10 };
                let dist = self.decode_dist(rc, inb, len);
                if dist == 0xFFFF_FFFF {
                    self.ended = true;
                    return inb.check("LZMA");
                }
                self.reps = [dist, self.reps[0], self.reps[1], self.reps[2]];
            } else {
                if w.valid == 0 {
                    return Err(corrupt("LZMA: repeat match before any data"));
                }
                if rc.bit(&mut self.is_rep0[st], inb) == 0 {
                    if rc.bit(&mut self.is_rep0_long[st * POS_STATES_MAX + pos_state], inb) == 0 {
                        if !w.has_dist(self.reps[0]) {
                            return Err(corrupt("LZMA: distance beyond window"));
                        }
                        self.state = if st < 7 { 9 } else { 11 };
                        let b = w.get(self.reps[0]);
                        w.put(b);
                        continue;
                    }
                } else {
                    let dist;
                    if rc.bit(&mut self.is_rep1[st], inb) == 0 {
                        dist = self.reps[1];
                    } else {
                        if rc.bit(&mut self.is_rep2[st], inb) == 0 {
                            dist = self.reps[2];
                        } else {
                            dist = self.reps[3];
                            self.reps[3] = self.reps[2];
                        }
                        self.reps[2] = self.reps[1];
                    }
                    self.reps[1] = self.reps[0];
                    self.reps[0] = dist;
                }
                len = self.rep_len.decode(rc, inb, pos_state);
                self.state = if st < 7 { 8 } else { 11 };
            }
            if !w.has_dist(self.reps[0]) {
                return Err(corrupt("LZMA: distance beyond window"));
            }
            let total = len as usize + MATCH_MIN_LEN;
            let n = total.min(limit - w.pos);
            w.copy_match(self.reps[0], n);
            self.rem_len = total - n;
        }
        inb.check("LZMA")
    }

    #[inline(always)]
    fn decode_dist<R: Read>(&mut self, rc: &mut Rc, inb: &mut InBuf<R>, len: u32) -> u32 {
        let ls = len.min(3) as usize;
        let slot = rc.bittree(&mut self.pos_slot[ls], 6, inb);
        if slot < 4 {
            return slot;
        }
        let nd = (slot >> 1) - 1;
        let mut dist = (2 | (slot & 1)) << nd;
        if slot < END_POS_MODEL_INDEX {
            let base = (dist - slot) as usize;
            dist += rc.bittree_rev(&mut self.pos_special[base..], nd, inb);
        } else {
            dist += rc.direct(nd - 4, inb) << 4;
            dist += rc.bittree_rev(&mut self.align, 4, inb);
        }
        dist
    }
}

/// Effective window size: no larger than what the stream can reference.
pub(crate) fn window_size(dict: u64, unpack: u64) -> usize {
    dict.min(unpack).max(4096) as usize
}

/// Classic LZMA (7z method 03 01 01) as a streaming reader of exactly `unpack_size` bytes.
pub(crate) struct LzmaReader<R> {
    inb: InBuf<R>,
    rc: Option<Rc>,
    dec: LzmaDec,
    win: Window,
    remaining: u64,
}

impl<R: Read> LzmaReader<R> {
    /// `props`: the 5-byte 7z coder properties.
    pub(crate) fn new(inner: R, props: &[u8], unpack_size: u64, max_dict: u64) -> io::Result<Self> {
        if props.len() < 5 {
            return Err(corrupt("LZMA: properties too short"));
        }
        let p = Props::from_byte(props[0])?;
        let dict = u32::from_le_bytes([props[1], props[2], props[3], props[4]]) as u64;
        let cap = window_size(dict, unpack_size);
        if cap as u64 > max_dict {
            return Err(crate::limit_err(format!(
                "LZMA dictionary {cap} bytes exceeds limit {max_dict}"
            )));
        }
        Ok(LzmaReader {
            inb: InBuf::new(inner),
            rc: None,
            dec: LzmaDec::new(p),
            win: Window::new(cap),
            remaining: unpack_size,
        })
    }
}

impl<R: Read> Read for LzmaReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.remaining == 0 || buf.is_empty() {
            return Ok(0);
        }
        if self.rc.is_none() {
            self.rc = Some(Rc::init(&mut self.inb, true)?);
        }
        let rc = self.rc.as_mut().expect("initialised above");
        if self.win.pos == self.win.cap() {
            self.win.pos = 0;
        }
        let start = self.win.pos;
        let want = (buf.len() as u64)
            .min(self.remaining)
            .min((self.win.cap() - start) as u64) as usize;
        if self.dec.ended {
            return Err(corrupt("LZMA: end marker before declared size"));
        }
        self.dec
            .decode(rc, &mut self.inb, &mut self.win, start + want)?;
        let got = self.win.pos - start;
        if got == 0 {
            return Err(corrupt("LZMA: end marker before declared size"));
        }
        buf[..got].copy_from_slice(&self.win.buf[start..start + got]);
        self.remaining -= got as u64;
        Ok(got)
    }
}

/// LZMA2 dictionary size from its 1-byte property.
pub(crate) fn lzma2_dict_size(p: u8) -> io::Result<u64> {
    if p > 40 {
        return Err(corrupt("LZMA2: invalid dictionary property"));
    }
    if p == 40 {
        return Ok(0xFFFF_FFFF);
    }
    Ok((2u64 | (p as u64 & 1)) << (p / 2 + 11))
}

#[derive(PartialEq, Eq, Clone, Copy)]
enum ChunkKind {
    None,
    Raw,
    Lzma,
}

/// LZMA2 (7z method 21) as a streaming reader of exactly `unpack_size` bytes.
pub(crate) struct Lzma2Reader<R> {
    inb: InBuf<R>,
    dec: Option<LzmaDec>,
    rc: Option<Rc>,
    win: Window,
    remaining: u64,
    chunk: ChunkKind,
    chunk_left: usize,
    chunk_packed_end: u64,
    need_dict_reset: bool,
    need_props: bool,
    need_state_reset: bool,
    finished: bool,
}

impl<R: Read> Lzma2Reader<R> {
    pub(crate) fn new(inner: R, props: &[u8], unpack_size: u64, max_dict: u64) -> io::Result<Self> {
        let p = *props
            .first()
            .ok_or_else(|| corrupt("LZMA2: missing property"))?;
        let dict = lzma2_dict_size(p)?;
        let cap = window_size(dict, unpack_size);
        if cap as u64 > max_dict {
            return Err(crate::limit_err(format!(
                "LZMA2 dictionary {cap} bytes exceeds limit {max_dict}"
            )));
        }
        Ok(Lzma2Reader {
            inb: InBuf::new(inner),
            dec: None,
            rc: None,
            win: Window::new(cap),
            remaining: unpack_size,
            chunk: ChunkKind::None,
            chunk_left: 0,
            chunk_packed_end: 0,
            need_dict_reset: true,
            need_props: true,
            need_state_reset: true,
            finished: false,
        })
    }

    fn be16(&mut self) -> usize {
        let hi = self.inb.byte() as usize;
        let lo = self.inb.byte() as usize;
        (hi << 8) | lo
    }

    fn end_chunk(&mut self) -> io::Result<()> {
        if self.chunk == ChunkKind::Lzma {
            let rc = self
                .rc
                .as_ref()
                .ok_or_else(|| corrupt("LZMA2: no range coder"))?;
            if self.inb.consumed() != self.chunk_packed_end || !rc.is_finished_ok() {
                return Err(corrupt("LZMA2: chunk packed size mismatch"));
            }
            if self.dec.as_ref().is_some_and(|d| d.rem_len != 0) {
                return Err(corrupt("LZMA2: match crosses chunk boundary"));
            }
        }
        self.chunk = ChunkKind::None;
        Ok(())
    }

    fn next_chunk(&mut self) -> io::Result<bool> {
        let control = self.inb.byte();
        self.inb.check("LZMA2")?;
        if control == 0 {
            self.finished = true;
            return Ok(false);
        }
        if control == 1 || control == 2 {
            if control == 1 {
                self.win.reset();
                self.need_dict_reset = false;
                // xz rule: after a dictionary reset the next LZMA chunk must reset state.
                self.need_state_reset = true;
            } else if self.need_dict_reset {
                return Err(corrupt("LZMA2: missing dictionary reset"));
            }
            self.chunk_left = self.be16() + 1;
            self.inb.check("LZMA2")?;
            self.chunk = ChunkKind::Raw;
            return Ok(true);
        }
        if control < 0x80 {
            return Err(corrupt("LZMA2: invalid control byte"));
        }
        let mode = (control >> 5) & 3;
        let unpacked = (((control & 0x1F) as usize) << 16) + self.be16() + 1;
        let packed = self.be16() + 1;
        self.inb.check("LZMA2")?;
        if mode == 3 {
            self.win.reset();
            self.need_dict_reset = false;
        } else if self.need_dict_reset {
            return Err(corrupt("LZMA2: missing dictionary reset"));
        }
        if mode >= 2 {
            let p = Props::from_byte(self.inb.byte())?;
            self.inb.check("LZMA2")?;
            if p.lc + p.lp > 4 {
                return Err(corrupt("LZMA2: lc + lp > 4"));
            }
            match self.dec.as_mut() {
                Some(d) => d.reset(p),
                None => self.dec = Some(LzmaDec::new(p)),
            }
            self.need_props = false;
            self.need_state_reset = false;
        } else if self.need_props {
            return Err(corrupt("LZMA2: missing properties"));
        } else if mode == 1 {
            let d = self
                .dec
                .as_mut()
                .ok_or_else(|| corrupt("LZMA2: no decoder"))?;
            let p = d.props;
            d.reset(p);
            self.need_state_reset = false;
        } else if self.need_state_reset {
            return Err(corrupt("LZMA2: missing state reset"));
        }
        let start = self.inb.consumed();
        self.rc = Some(Rc::init(&mut self.inb, true)?);
        self.chunk_packed_end = start + packed as u64;
        self.chunk_left = unpacked;
        self.chunk = ChunkKind::Lzma;
        if let Some(d) = self.dec.as_mut() {
            d.ended = false;
        }
        Ok(true)
    }
}

impl<R: Read> Read for Lzma2Reader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.remaining == 0 || buf.is_empty() {
            return Ok(0);
        }
        while self.chunk_left == 0 {
            self.end_chunk()?;
            if self.finished || !self.next_chunk()? {
                return Err(corrupt("LZMA2: stream ended before declared size"));
            }
        }
        if self.win.pos == self.win.cap() {
            self.win.pos = 0;
        }
        let start = self.win.pos;
        let want = (buf.len() as u64)
            .min(self.remaining)
            .min(self.chunk_left as u64)
            .min((self.win.cap() - start) as u64) as usize;
        match self.chunk {
            ChunkKind::Raw => {
                let (lo, hi) = (start, start + want);
                self.inb.read_into(&mut self.win.buf[lo..hi]);
                self.inb.check("LZMA2")?;
                self.win.pos = hi;
                self.win.valid += want as u64;
                self.win.total += want as u64;
            }
            ChunkKind::Lzma => {
                let dec = self
                    .dec
                    .as_mut()
                    .ok_or_else(|| corrupt("LZMA2: no decoder"))?;
                let rc = self
                    .rc
                    .as_mut()
                    .ok_or_else(|| corrupt("LZMA2: no range coder"))?;
                dec.decode(rc, &mut self.inb, &mut self.win, start + want)?;
                if dec.ended || self.win.pos - start != want {
                    return Err(corrupt("LZMA2: unexpected end marker"));
                }
                if self.inb.consumed() > self.chunk_packed_end {
                    return Err(corrupt("LZMA2: chunk overran its packed size"));
                }
            }
            ChunkKind::None => return Err(corrupt("LZMA2: no chunk")),
        }
        buf[..want].copy_from_slice(&self.win.buf[start..start + want]);
        self.chunk_left -= want;
        self.remaining -= want as u64;
        if self.chunk_left == 0 {
            self.end_chunk()?;
        }
        Ok(want)
    }
}

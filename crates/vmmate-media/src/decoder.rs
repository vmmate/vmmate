//! The H.264 decoder front, independent of the decoding backend: byte stream in, display-order
//! pictures out (what an `IMFTransform` decoder needs under it).

use crate::h264::ps::Sps;
use crate::h264::{AccessUnit, AnnexB, Assembler, Stamp, StreamError};
use crate::reorder::Reorder;
use std::collections::VecDeque;

/// A decoding backend, possibly asynchronous: access units are submitted with a tag, and each
/// comes back from `collect` once, with its frame (None: no picture) or its failure.
pub trait Backend {
    /// Clone shares the decoded picture (a reference), for concealment.
    type Frame: Clone;
    /// Starts decoding `au`.
    fn submit(&mut self, au: &AccessUnit, tag: u64);
    /// The results available now; `wait`: after every submitted access unit has finished.
    fn collect(&mut self, wait: bool) -> Vec<(u64, BackendResult<Self::Frame>)>;
    /// Forgets decoder state (flush/seek); the next access unit should be a random access point.
    fn reset(&mut self);
}

/// One access unit's result.
pub type BackendResult<F> = Result<Option<F>, DecodeError>;

/// What a submitted access unit becomes once its frame is back.
struct InFlight {
    epoch: u64,
    poc: i64,
    idr: bool,
    time: Option<Stamp>,
    format: FrameFormat,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DecodeError {
    /// The stream uses something this decoder does not handle; the media type must be refused.
    Unsupported(&'static str),
    /// The backend failed (an OSStatus on macOS).
    Backend(i32),
}

impl From<StreamError> for DecodeError {
    fn from(e: StreamError) -> Self {
        match e {
            StreamError::Unsupported(w) => DecodeError::Unsupported(w),
        }
    }
}

/// What the output media type is made of, from the SPS of the pictures that use it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrameFormat {
    /// Decoded size in whole macroblocks.
    pub coded: (u32, u32),
    /// Visible rectangle (x, y, width, height) inside the coded frame.
    pub crop: (u32, u32, u32, u32),
    pub sar: (u32, u32),
    pub full_range: bool,
    /// colour_primaries, transfer_characteristics, matrix_coefficients (H.264 Table E-3..E-5).
    pub colour: Option<(u8, u8, u8)>,
    /// Frame rate as (numerator, denominator), from VUI timing (two ticks per frame).
    pub frame_rate: Option<(u32, u32)>,
    pub profile_idc: u8,
    pub level_idc: u8,
}

impl FrameFormat {
    pub fn from_sps(s: &Sps) -> FrameFormat {
        let vui = s.vui.as_ref();
        FrameFormat {
            coded: s.coded_size(),
            crop: s.crop_rect(),
            sar: vui.and_then(|v| v.sar).unwrap_or((1, 1)),
            full_range: vui.is_some_and(|v| v.full_range),
            colour: vui.and_then(|v| v.colour),
            frame_rate: vui
                .and_then(|v| v.timing)
                .map(|(tick, scale)| reduce(scale as u64, tick as u64 * 2)),
            profile_idc: s.profile_idc,
            level_idc: s.level_idc,
        }
    }
}

fn reduce(n: u64, d: u64) -> (u32, u32) {
    let (mut a, mut b) = (n, d);
    while b != 0 {
        (a, b) = (b, a % b);
    }
    let (n, d) = match (n.checked_div(a), d.checked_div(a)) {
        (Some(n), Some(d)) => (n, d),
        _ => (n, d),
    };
    // Two ticks of a u32 time base can exceed u32: halve both until they fit.
    let s = (64 - n.max(d).leading_zeros()).saturating_sub(32);
    ((n >> s) as u32, ((d >> s) as u32).max(1))
}

/// A decoded picture in display order.
pub struct Picture<F> {
    pub frame: F,
    /// The stamp of the input sample the picture's access unit started in, if it carried one.
    pub time: Option<Stamp>,
    pub format: FrameFormat,
}

pub struct H264Decoder<B: Backend> {
    backend: B,
    split: AnnexB,
    asm: Assembler,
    reorder: Reorder<Picture<B::Frame>>,
    out: VecDeque<Picture<B::Frame>>,
    low_latency: bool,
    format: Option<FrameFormat>,
    errors: u64,
    /// The last decoded picture and its format, repeated in place of a picture the backend
    /// could not decode (truncated or corrupt slices), as decoders conceal errors.
    last: Option<(B::Frame, FrameFormat)>,
    /// Access units waiting for room in `out`: decoded pictures hold GPU surfaces, so at most
    /// MAX_OUT wait for the caller and the rest stay compressed.
    pending: VecDeque<AccessUnit>,
    /// A drain is waiting for `pending` to empty before the reorder buffer is flushed out.
    draining: bool,
    /// An error from decoding during `pop`, reported by the next `push` or `drain`.
    deferred: Option<DecodeError>,
    /// Submitted access units by tag, and results waiting for an earlier tag's.
    in_flight: std::collections::BTreeMap<u64, InFlight>,
    done: std::collections::BTreeMap<u64, BackendResult<B::Frame>>,
    next_tag: u64,
}

/// Access units decoding at once (hides the hardware decoder's latency; each holds a surface).
const MAX_IN_FLIGHT: usize = 4;

/// Decoded pictures that may wait for the caller (plus up to the reorder depth inside).
const MAX_OUT: usize = 4;

impl<B: Backend> H264Decoder<B> {
    pub fn new(backend: B) -> Self {
        H264Decoder {
            backend,
            split: AnnexB::default(),
            asm: Assembler::default(),
            reorder: Reorder::new(16),
            out: VecDeque::new(),
            low_latency: false,
            format: None,
            errors: 0,
            last: None,
            pending: VecDeque::new(),
            draining: false,
            deferred: None,
            in_flight: Default::default(),
            done: Default::default(),
            next_tag: 0,
        }
    }

    pub fn backend(&self) -> &B {
        &self.backend
    }

    /// Low-latency mode (CODECAPI_AVLowLatencyMode): every input sample is taken to end on a
    /// picture boundary and pictures leave in decoding order.
    pub fn set_low_latency(&mut self, on: bool) {
        self.low_latency = on;
        if on {
            let due = self.reorder.set_depth(0);
            self.out.extend(due);
        }
    }

    /// Feeds a piece of the Annex B byte stream.
    pub fn push(&mut self, data: &[u8], time: Option<Stamp>) -> Result<(), DecodeError> {
        if let Some(e) = self.deferred.take() {
            return Err(e);
        }
        for nal in self.split.push(data, time) {
            if let Some(au) = self.asm.push(nal)? {
                self.pending.push_back(au);
            }
        }
        if self.low_latency {
            self.end_of_picture()?;
        }
        self.pump()
    }

    /// Decodes waiting access units while there is room for their pictures.
    fn pump(&mut self) -> Result<(), DecodeError> {
        self.harvest(false);
        while self.out.len() < MAX_OUT
            && let Some(au) = self.pending.pop_front()
        {
            if self.in_flight.len() >= MAX_IN_FLIGHT {
                self.harvest(true);
            }
            self.decode(au)?;
            self.harvest(false);
        }
        if self.draining && self.pending.is_empty() {
            self.harvest(true);
            self.draining = false;
            let rest = self.reorder.drain();
            self.out.extend(rest);
        }
        Ok(())
    }

    /// Takes finished frames from the backend into the reorder buffer, in submission order.
    /// `wait`: everything submitted is finished first (access units without a result failed).
    fn harvest(&mut self, wait: bool) {
        if self.in_flight.is_empty() {
            return;
        }
        for (tag, r) in self.backend.collect(wait) {
            if self.in_flight.contains_key(&tag) {
                self.done.insert(tag, r);
            }
        }
        while let Some((&tag, _)) = self.in_flight.first_key_value() {
            let r = match self.done.remove(&tag) {
                Some(r) => r,
                None if wait => Err(DecodeError::Backend(-1)),
                None => break,
            };
            let meta = self.in_flight.remove(&tag).unwrap();
            self.finish(meta, r);
        }
    }

    /// Queues an access unit's result: its frame, or a concealment on failure.
    fn finish(&mut self, m: InFlight, r: BackendResult<B::Frame>) {
        let frame = match r {
            Ok(f) => f,
            Err(e) => {
                if std::env::var_os("VMMATE_MEDIA_TRACE").is_some() {
                    eprintln!("vmmate-media: access unit poc {} failed: {e:?}", m.poc);
                }
                self.errors += 1;
                // Conceal: repeat the previous picture when it has this picture's format (not
                // across an IDR: its references are gone).
                match &self.last {
                    Some((f, fmt)) if !m.idr && *fmt == m.format => Some(f.clone()),
                    _ => None,
                }
            }
        };
        if let Some(frame) = frame {
            self.last = Some((frame.clone(), m.format.clone()));
            self.format = Some(m.format.clone());
            let due = self.reorder.push(
                m.epoch,
                m.poc,
                Picture {
                    frame,
                    time: m.time,
                    format: m.format,
                },
            );
            self.out.extend(due);
        }
    }

    /// Takes frames the backend finished in the meantime (before `peek`).
    /// Waits for every access unit being decoded, then takes the results (as `poll`).
    pub fn wait(&mut self) {
        self.harvest(true);
        self.poll();
    }

    pub fn poll(&mut self) {
        if let Err(e) = self.pump() {
            self.deferred = Some(e);
        }
    }

    /// The input so far ends on a picture boundary.
    pub fn end_of_picture(&mut self) -> Result<(), DecodeError> {
        if let Some(nal) = self.split.finish()
            && let Some(au) = self.asm.push(nal)?
        {
            self.pending.push_back(au);
        }
        if let Some(au) = self.asm.finish() {
            self.pending.push_back(au);
        }
        Ok(())
    }

    /// End of stream (MFT_MESSAGE_COMMAND_DRAIN): everything buffered is decoded and output.
    pub fn drain(&mut self) -> Result<(), DecodeError> {
        if let Some(e) = self.deferred.take() {
            return Err(e);
        }
        self.end_of_picture()?;
        self.draining = true;
        self.pump()
    }

    /// Discards buffered input and pictures (MFT_MESSAGE_COMMAND_FLUSH, seeks).
    pub fn flush(&mut self) {
        self.split.reset();
        self.asm.reset();
        self.reorder.clear();
        self.out.clear();
        self.pending.clear();
        self.draining = false;
        self.deferred = None;
        self.in_flight.clear();
        self.done.clear();
        self.last = None;
        self.backend.reset();
    }

    /// The next picture in display order.
    pub fn pop(&mut self) -> Option<Picture<B::Frame>> {
        let p = self.out.pop_front();
        if let Err(e) = self.pump() {
            self.deferred = Some(e);
        }
        p
    }

    pub fn peek(&self) -> Option<&Picture<B::Frame>> {
        self.out.front()
    }

    pub fn has_output(&self) -> bool {
        !self.out.is_empty()
    }

    /// Pictures ready for output plus access units waiting or decoding.
    pub fn queued(&self) -> usize {
        self.out.len() + self.pending.len() + self.in_flight.len()
    }

    /// Access units the backend failed to decode (corrupt data); decoding goes on after them.
    pub fn errors(&self) -> u64 {
        self.errors
    }

    /// The format of the most recently decoded picture (or of the first SPS before that).
    pub fn format(&self) -> Option<FrameFormat> {
        self.format
            .clone()
            .or_else(|| self.asm.first_sps().map(FrameFormat::from_sps))
    }

    /// Slices dropped (missing parameter sets, corrupt headers) so far.
    pub fn dropped(&self) -> u64 {
        self.asm.dropped
    }

    fn decode(&mut self, au: AccessUnit) -> Result<(), DecodeError> {
        if let Some(why) = au.sps.unsupported() {
            return Err(DecodeError::Unsupported(why));
        }
        let depth = if self.low_latency {
            0
        } else {
            au.sps.reorder_depth() as usize
        };
        if depth != self.reorder.depth() {
            // Frames still decoding go in first, under the old depth.
            self.harvest(true);
            let due = self.reorder.set_depth(depth);
            self.out.extend(due);
        }
        let tag = self.next_tag;
        self.next_tag += 1;
        self.in_flight.insert(
            tag,
            InFlight {
                epoch: au.epoch,
                poc: au.poc,
                idr: au.idr,
                time: au.time,
                format: FrameFormat::from_sps(&au.sps),
            },
        );
        self.backend.submit(&au, tag);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Records (poc, nal count) per access unit instead of decoding; results come back one
    /// call late unless waited for (like an asynchronous decoder).
    #[derive(Default)]
    struct Fake(Vec<(u64, BackendResult<(i64, usize)>)>);
    impl Backend for Fake {
        type Frame = (i64, usize);
        fn submit(&mut self, au: &AccessUnit, tag: u64) {
            self.0.push((tag, Ok(Some((au.poc, au.nals.len())))));
        }
        fn collect(&mut self, wait: bool) -> Vec<(u64, BackendResult<(i64, usize)>)> {
            let keep = if wait { 0 } else { 1.min(self.0.len()) };
            let n = self.0.len() - keep;
            self.0.drain(..n).collect()
        }
        fn reset(&mut self) {
            self.0.clear();
        }
    }

    #[test]
    fn frame_rate_reduced() {
        assert_eq!(reduce(60, 2), (30, 1));
        assert_eq!(reduce(60000, 2002), (30000, 1001));
    }

    #[test]
    fn output_queue_is_bounded() {
        // Many tiny IDR pictures in one push: at most MAX_OUT decoded at a time, all eventually.
        #[derive(Default)]
        struct W(Vec<u8>, u32);
        impl W {
            fn bit(&mut self, b: u32) {
                if self.1.is_multiple_of(8) {
                    self.0.push(0);
                }
                if b != 0 {
                    *self.0.last_mut().unwrap() |= 0x80 >> (self.1 % 8);
                }
                self.1 += 1;
            }
            fn u(&mut self, n: u32, v: u32) {
                for i in (0..n).rev() {
                    self.bit((v >> i) & 1);
                }
            }
            fn ue(&mut self, v: u32) {
                let x = v + 1;
                let len = 32 - x.leading_zeros();
                self.u(len - 1, 0);
                self.u(len, x);
            }
            fn done(mut self, header: u8) -> Vec<u8> {
                self.bit(1); // rbsp_stop_one_bit
                let mut v = vec![0, 0, 0, 1, header];
                v.extend(self.0);
                v
            }
        }
        let mut sps = W::default();
        sps.u(8, 66);
        sps.u(8, 0);
        sps.u(8, 10);
        for v in [0, 0, 2, 1] {
            sps.ue(v); // id, log2_max_frame_num-4, poc type 2, max refs
        }
        sps.bit(0);
        sps.ue(0);
        sps.ue(0); // 16x16
        for b in [1, 1, 0, 0] {
            sps.bit(b); // frame_mbs_only, direct_8x8, no crop, no VUI
        }
        let mut pps = W::default();
        for v in [0, 0] {
            pps.ue(v);
        }
        pps.u(2, 0);
        for v in [0, 0, 0] {
            pps.ue(v);
        }
        pps.u(3, 0);
        for _ in 0..3 {
            pps.ue(0); // se(0) == ue(0)
        }
        pps.u(3, 0);
        let mut stream = [sps.done(0x67), pps.done(0x68)].concat();
        for i in 0..50 {
            let mut idr = W::default();
            idr.ue(0);
            idr.ue(7);
            idr.ue(0);
            idr.u(4, 0); // frame_num
            idr.ue(i % 2); // idr_pic_id differs from the previous picture
            idr.u(2, 0); // dec_ref_pic_marking
            stream.extend(idr.done(0x65));
        }
        let mut d = H264Decoder::new(Fake::default());
        d.push(&stream, None).unwrap();
        assert!(d.out.len() <= MAX_OUT, "{} decoded at once", d.out.len());
        d.drain().unwrap();
        let mut n = 0;
        while d.pop().is_some() {
            assert!(d.out.len() <= MAX_OUT + 16);
            n += 1;
        }
        assert_eq!(n, 50);
    }

    #[test]
    fn empty_input_outputs_nothing() {
        let mut d = H264Decoder::new(Fake::default());
        d.push(&[0, 0, 1], None).unwrap();
        d.drain().unwrap();
        assert!(d.pop().is_none());
    }
}

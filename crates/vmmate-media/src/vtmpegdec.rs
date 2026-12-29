//! The native MPEG-1/MPEG-2 video decoder behind `abi::CREATE_MPEG_VIDEO`: access units in
//! decoding order to VideoToolbox (`vt::VtMpeg`), pictures out in display order (B pictures
//! straight through, I and P pictures held until the next reference picture arrives, as
//! ISO/IEC 11172-2 orders them), each with the time its access unit came with.

use crate::mpegvideo::{self, B_PICTURE, Sequence};
use crate::vt::{VtFrame, VtMpeg};
use std::collections::VecDeque;

/// Pictures kept ready before the oldest is dropped (a caller that never pops cannot grow it).
const MAX_QUEUED: usize = 16;

/// A decoded picture in display order.
pub struct Picture {
    pub frame: VtFrame,
    /// (time, duration) in 100 ns of the access unit, if it had one.
    pub time: Option<(i64, i64)>,
    /// The picture's size (even, the stream's size rounded down).
    pub width: u32,
    pub height: u32,
    pub rate: Option<(u32, u32)>,
}

pub struct MpegDecoder {
    vt: VtMpeg,
    seq: Option<Sequence>,
    held: Option<Picture>,
    out: VecDeque<Picture>,
}

impl MpegDecoder {
    pub fn new(mpeg2: bool) -> MpegDecoder {
        MpegDecoder {
            vt: VtMpeg::new(mpeg2),
            seq: None,
            held: None,
            out: VecDeque::new(),
        }
    }

    /// Decodes one access unit. Units before the first sequence header, without a picture, or B
    /// pictures before any reference picture are skipped; a unit the decoder rejects is dropped
    /// (the stream goes on).
    pub fn push(&mut self, au: &[u8], time: Option<(i64, i64)>) {
        if let Some(s) = mpegvideo::find_sequence(au) {
            self.seq = Some(s);
        }
        let Some(seq) = self.seq else { return };
        let Some(ty) = mpegvideo::picture_type(au) else {
            return;
        };
        if ty == B_PICTURE && self.held.is_none() {
            return;
        }
        let Ok(Some(frame)) = self.vt.decode(au, seq.width, seq.height) else {
            return;
        };
        let (fw, fh) = frame.size();
        let pic = Picture {
            frame,
            time,
            width: seq.width.min(fw) & !1,
            height: seq.height.min(fh) & !1,
            rate: seq.rate,
        };
        if ty == B_PICTURE {
            self.queue(pic);
        } else if let Some(prev) = self.held.replace(pic) {
            self.queue(prev);
        }
    }

    fn queue(&mut self, p: Picture) {
        if self.out.len() >= MAX_QUEUED {
            self.out.pop_front();
        }
        self.out.push_back(p);
    }

    /// End of stream: the held reference picture comes out.
    pub fn drain(&mut self) {
        if let Some(p) = self.held.take() {
            self.queue(p);
        }
    }

    /// Drops every picture and the decoder's references (seek, flush).
    pub fn flush(&mut self) {
        self.vt.reset();
        self.held = None;
        self.out.clear();
    }

    pub fn peek(&self) -> Option<&Picture> {
        self.out.front()
    }

    pub fn pop(&mut self) -> Option<Picture> {
        self.out.pop_front()
    }

    pub fn queued(&self) -> usize {
        self.out.len()
    }
}

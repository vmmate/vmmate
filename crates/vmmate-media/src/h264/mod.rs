//! H.264 byte streams (ITU-T H.264 Annex B) into access units: NAL unit splitting, parameter
//! sets, picture boundaries (§7.4.1.2.3, §7.4.1.2.4) and picture order counts.
//!
//! Media Foundation's H.264 decoder takes an Annex B byte stream cut at arbitrary points, so the
//! decoder finds NAL units and pictures itself; the decoding backend gets one access unit at a
//! time with the parameter sets it uses.

pub mod ps;
pub mod slice;

use crate::bits::BitError;
use ps::{Pps, Sps};
use slice::{PocState, SliceHeader};
use std::collections::BTreeMap;

pub const NAL_SLICE: u8 = 1;
pub const NAL_IDR: u8 = 5;
pub const NAL_SEI: u8 = 6;
pub const NAL_SPS: u8 = 7;
pub const NAL_PPS: u8 = 8;
pub const NAL_AUD: u8 = 9;
/// Non-VCL NAL units kept ahead of an access unit's first slice.
const MAX_PREFIX_NALS: usize = 64;
/// The largest NAL unit kept (a 16384x16384 intra slice stays far below; larger is garbage).
const MAX_NAL_BYTES: usize = 64 << 20;
/// NAL units one access unit may hold (only stops unbounded growth on garbage input).
const MAX_AU_NALS: usize = 8192;

/// An input sample's time and duration (100 ns units in Media Foundation; duration 0 when the
/// sample has none).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stamp {
    pub time: i64,
    pub duration: i64,
}

/// A NAL unit (header byte first, no start code, no trailing zero bytes), with the stamp of the
/// input sample it started in when it is the first NAL unit that started there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Nal {
    pub data: Vec<u8>,
    pub time: Option<Stamp>,
}

impl Nal {
    pub fn nal_type(&self) -> u8 {
        self.data[0] & 0x1f
    }
    pub fn ref_idc(&self) -> u8 {
        (self.data[0] >> 5) & 3
    }
}

/// Splits an Annex B byte stream, delivered in pieces, into NAL units.
#[derive(Default)]
pub struct AnnexB {
    buf: Vec<u8>,
    /// Where scanning for the next start code resumes.
    scan: usize,
    /// Start of the current NAL unit's payload in `buf` (after its start code), once seen.
    start: Option<usize>,
    /// (offset in buf, stamp) of each pushed piece that carried a stamp and has not been used.
    marks: Vec<(usize, Stamp)>,
    /// NAL units dropped for size.
    pub dropped: u64,
}

impl AnnexB {
    /// Appends a piece of the stream; returns the NAL units it completed.
    pub fn push(&mut self, data: &[u8], time: Option<Stamp>) -> Vec<Nal> {
        if let Some(t) = time {
            self.marks.push((self.buf.len(), t));
        }
        self.buf.extend_from_slice(data);
        let mut out = Vec::new();
        // A start code is 00 00 01; scanning resumes 2 bytes back so a code split across pieces
        // is found.
        let mut i = self.scan;
        while i + 3 <= self.buf.len() {
            if self.buf[i + 2] > 1 {
                i += 3;
                continue;
            }
            if self.buf[i] == 0 && self.buf[i + 1] == 0 && self.buf[i + 2] == 1 {
                if let Some(s) = self.start {
                    self.emit(s, i, &mut out);
                }
                self.start = Some(i + 3);
                i += 3;
            } else {
                i += 1;
            }
        }
        self.scan = i
            .min(self.buf.len().saturating_sub(2))
            .max(self.start.unwrap_or(0));
        self.compact();
        // A NAL unit that never ends (or garbage without start codes) must not grow the buffer
        // without bound: drop what is buffered.
        if self.buf.len() > MAX_NAL_BYTES {
            *self = AnnexB {
                dropped: self.dropped + 1,
                ..AnnexB::default()
            };
        }
        out
    }

    /// The stream ended (or an input sample is known to end on a NAL boundary): the pending
    /// bytes form the last NAL unit.
    pub fn finish(&mut self) -> Option<Nal> {
        let mut out = Vec::new();
        if let Some(s) = self.start.take() {
            let end = self.buf.len();
            self.emit(s, end, &mut out);
        }
        self.buf.clear();
        self.marks.clear();
        self.scan = 0;
        out.pop()
    }

    /// Drops everything buffered (flush, seek).
    pub fn reset(&mut self) {
        *self = AnnexB::default();
    }

    fn emit(&mut self, s: usize, end: usize, out: &mut Vec<Nal>) {
        let mut e = end;
        while e > s && self.buf[e - 1] == 0 {
            e -= 1; // trailing_zero_8bits and the leading zero of a 4-byte start code
        }
        // The time of the piece the NAL unit's start code began in (s - 3), used once.
        // The piece the 3-byte start code begins in (a leading zero_byte or trailing zeros of the
        // previous NAL unit may sit in the piece before).
        let code = s.saturating_sub(3);
        let mut time = None;
        if let Some(k) = self.marks.iter().rposition(|&(off, _)| off <= code) {
            time = Some(self.marks[k].1);
            self.marks.drain(..=k);
        }
        if e > s {
            out.push(Nal {
                data: self.buf[s..e].to_vec(),
                time,
            });
        }
    }

    /// Drops consumed bytes so the buffer holds only the current NAL unit.
    fn compact(&mut self) {
        // Keep the current NAL unit from its start code (with a possible zero_byte), or, before
        // any start code, the last byte that could be a zero_byte.
        let keep_from = match self.start {
            Some(s) => s - 3,
            None => self.scan,
        }
        .saturating_sub(1);
        if keep_from > 0 && keep_from >= self.buf.len() / 2 {
            self.buf.drain(..keep_from);
            self.scan -= keep_from;
            if let Some(s) = self.start.as_mut() {
                *s -= keep_from;
            }
            // The piece the kept bytes begin in keeps its mark (moved to offset 0).
            if let Some(k) = self.marks.iter().rposition(|&(off, _)| off <= keep_from) {
                self.marks.drain(..k);
            }
            for m in self.marks.iter_mut() {
                m.0 = m.0.saturating_sub(keep_from);
            }
        }
    }
}

/// A complete access unit (one primary coded frame) ready for a decoding backend.
#[derive(Debug, Clone)]
pub struct AccessUnit {
    /// The NAL units to decode: slices and SEI, without parameter sets, delimiters or filler.
    pub nals: Vec<Vec<u8>>,
    /// The active SPS (raw NAL unit, header byte first) and the PPSs that refer to it.
    pub sps_nal: Vec<u8>,
    pub pps_nals: Vec<Vec<u8>>,
    pub sps: Sps,
    pub idr: bool,
    /// Output order: (epoch, picture order count). The epoch advances at each IDR picture or
    /// memory_management_control_operation 5, after which counts restart.
    pub epoch: u64,
    pub poc: i64,
    pub time: Option<Stamp>,
}

/// Why an access unit could not be formed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamError {
    /// The stream needs a feature this decoder does not have (it should refuse the type).
    Unsupported(&'static str),
}

/// Groups NAL units into access units.
#[derive(Default)]
pub struct Assembler {
    sps: BTreeMap<u32, (Sps, Vec<u8>)>,
    pps: BTreeMap<u32, (Pps, Vec<u8>)>,
    cur: Vec<Nal>,
    cur_first: Option<(SliceHeader, u32)>, // first slice's header, its SPS id
    poc: PocState,
    epoch: u64,
    /// Slices dropped because their parameter sets were missing or their header was corrupt.
    pub dropped: u64,
}

impl Assembler {
    /// Feeds one NAL unit; returns the access unit it completed, if any.
    pub fn push(&mut self, nal: Nal) -> Result<Option<AccessUnit>, StreamError> {
        if nal.data.is_empty() || nal.data[0] & 0x80 != 0 {
            self.dropped += 1; // forbidden_zero_bit
            return Ok(None);
        }
        let t = nal.nal_type();
        // Before a picture's first usable slice only the latest access unit's prefix matters: an
        // AUD starts a new one, and a stream that never yields a decodable slice must not grow
        // the buffer without bound.
        if self.cur_first.is_none() && (t == NAL_AUD || self.cur.len() >= MAX_PREFIX_NALS) {
            self.dropped += self.cur.len() as u64;
            self.cur.clear();
        }
        // An access unit that never ends (garbage, endless filler) is cut off; the NAL unit then
        // starts the next one.
        if self.cur_first.is_some() && self.cur.len() >= MAX_AU_NALS {
            let forced = self.finish_au();
            let next = self.push(nal)?;
            return Ok(forced.or(next));
        }
        let mut done = None;
        match t {
            NAL_SLICE | NAL_IDR => {
                let h = SliceHeader::parse(
                    nal.ref_idc(),
                    t,
                    &nal.data[1..],
                    |id| self.pps.get(&id).map(|p| &p.0),
                    |id| self.sps.get(&id).map(|s| &s.0),
                );
                let h = match h {
                    Ok(h) => h,
                    Err(BitError::Unsupported(why)) => return Err(StreamError::Unsupported(why)),
                    Err(_) => {
                        self.dropped += 1;
                        return Ok(None);
                    }
                };
                let sps_id = self.pps[&h.pps_id].0.sps_id;
                if let Some((first, first_sps)) = &self.cur_first
                    && h.starts_new_picture(first, &self.sps[first_sps].0)
                {
                    done = self.finish_au();
                }
                if self.cur_first.is_none() {
                    self.cur_first = Some((h, sps_id));
                }
                self.cur.push(nal);
            }
            NAL_SEI | NAL_SPS | NAL_PPS | NAL_AUD | 15..=18 => {
                if self.cur_first.is_some() {
                    done = self.finish_au();
                }
                match t {
                    NAL_SPS => match Sps::parse(&nal.data[1..]) {
                        Ok(s) => {
                            // A different SPS under the same id invalidates the PPSs that referred
                            // to it (they would make CoreMedia refuse the parameter set).
                            if self.sps.get(&s.id).is_some_and(|old| old.1 != nal.data) {
                                self.pps.retain(|_, p| p.0.sps_id != s.id);
                            }
                            self.sps.insert(s.id, (s, nal.data.clone()));
                        }
                        Err(_) => self.dropped += 1,
                    },
                    NAL_PPS => match Pps::parse(&nal.data[1..]) {
                        Ok(p) => {
                            self.pps.insert(p.id, (p, nal.data.clone()));
                        }
                        Err(BitError::Unsupported(why)) => {
                            return Err(StreamError::Unsupported(why));
                        }
                        Err(_) => self.dropped += 1,
                    },
                    _ => {}
                }
                self.cur.push(nal);
            }
            // End of sequence/stream, filler, SPS extension, prefix (14) and extension (20) NAL
            // units of SVC/MVC streams, auxiliary slices: part of the current access unit.
            _ => self.cur.push(nal),
        }
        Ok(done)
    }

    /// Ends the current access unit (end of stream, or a known picture boundary).
    pub fn finish(&mut self) -> Option<AccessUnit> {
        if self.cur_first.is_some() {
            self.finish_au()
        } else {
            None
        }
    }

    /// Forgets the picture in progress (flush, seek). Parameter sets are kept.
    pub fn reset(&mut self) {
        self.cur.clear();
        self.cur_first = None;
        self.poc = PocState::default();
        self.epoch += 1;
    }

    /// The SPS with the lowest id (for media types before the first picture).
    pub fn first_sps(&self) -> Option<&Sps> {
        self.sps.values().next().map(|s| &s.0)
    }

    pub fn sps(&self, id: u32) -> Option<&Sps> {
        self.sps.get(&id).map(|s| &s.0)
    }

    fn finish_au(&mut self) -> Option<AccessUnit> {
        let (first, sps_id) = self.cur_first.take()?;
        let nals = std::mem::take(&mut self.cur);
        let (sps, sps_nal) = self.sps.get(&sps_id)?.clone();
        if first.idr || first.mmco5 {
            self.epoch += 1;
        }
        let poc = self.poc.next(&sps, &first);
        let time = nals.iter().find_map(|n| n.time);
        // Every PPS of this SPS (a stable set, so streams that alternate PPS ids keep one format
        // description); PPSs of a replaced SPS were dropped when it was replaced.
        let pps_nals = self
            .pps
            .values()
            .filter(|p| p.0.sps_id == sps_id)
            .map(|p| p.1.clone())
            .collect();
        let nals = nals
            .into_iter()
            .filter(|n| matches!(n.nal_type(), NAL_SLICE | NAL_IDR | NAL_SEI))
            .map(|n| n.data)
            .collect();
        Some(AccessUnit {
            nals,
            sps_nal,
            pps_nals,
            sps,
            idr: first.idr,
            epoch: self.epoch,
            poc,
            time,
        })
    }
}

/// The parameter sets of a media type's MF_MT_MPEG_SEQUENCE_HEADER as an Annex B byte stream:
/// the blob is either Annex B already or an avcC record (ISO/IEC 14496-15 §5.3.3.1: version 1,
/// profile, compatibility, level, length size, then counted 16-bit-length SPS and PPS lists).
pub fn sequence_header_to_annexb(blob: &[u8]) -> Option<Vec<u8>> {
    if blob.len() >= 4 && (blob[..3] == [0, 0, 1] || blob[..4] == [0, 0, 0, 1]) {
        return Some(blob.to_vec());
    }
    if blob.len() < 7 || blob[0] != 1 {
        return None;
    }
    let mut out = Vec::new();
    let mut pos = 5;
    for list in 0..2 {
        let count = *blob.get(pos)? as usize & if list == 0 { 0x1f } else { 0xff };
        pos += 1;
        for _ in 0..count {
            let len = u16::from_be_bytes([*blob.get(pos)?, *blob.get(pos + 1)?]) as usize;
            let nal = blob.get(pos + 2..pos + 2 + len)?;
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(nal);
            pos += 2 + len;
        }
    }
    (!out.is_empty()).then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_across_pieces() {
        let stream = [
            0, 0, 0, 1, 0x67, 1, 2, 0, 0, 1, 0x68, 3, 0, 0, 0, 0, 1, 0x65, 4, 5,
        ];
        for cut in 0..stream.len() {
            let mut a = AnnexB::default();
            let st = |t| {
                Some(Stamp {
                    time: t,
                    duration: 0,
                })
            };
            let mut nals = a.push(&stream[..cut], st(10));
            nals.extend(a.push(&stream[cut..], st(20)));
            nals.extend(a.finish());
            let d: Vec<_> = nals.iter().map(|n| n.data.clone()).collect();
            assert_eq!(
                d,
                vec![vec![0x67, 1, 2], vec![0x68, 3], vec![0x65, 4, 5]],
                "cut {cut}"
            );
            // Each time goes to the first NAL unit starting in its piece, once.
            let times: Vec<_> = nals.iter().filter_map(|n| n.time.map(|s| s.time)).collect();
            assert!(times.len() <= 2, "cut {cut}: {times:?}");
            // The first start code (00 00 00 01 at 0) is in piece 1 once cut >= 4; with cut <= 1
            // its 00 00 01 starts in piece 2. Cuts 2..3 split the start code itself.
            if cut >= 4 {
                assert_eq!(times.first(), Some(&10), "cut {cut}");
            } else if cut <= 1 {
                assert_eq!(times.first(), Some(&20), "cut {cut}");
            }
        }
    }

    #[test]
    fn avcc_sequence_header() {
        let avcc = [
            1, 0x64, 0, 0x1f, 0xff, 0xe1, 0, 2, 0x67, 0xaa, 1, 0, 1, 0x68,
        ];
        assert_eq!(
            sequence_header_to_annexb(&avcc).unwrap(),
            vec![0, 0, 0, 1, 0x67, 0xaa, 0, 0, 0, 1, 0x68]
        );
        assert_eq!(
            sequence_header_to_annexb(&[0, 0, 1, 0x67]).unwrap(),
            vec![0, 0, 1, 0x67]
        );
        assert!(sequence_header_to_annexb(&avcc[..9]).is_none());
        assert!(sequence_header_to_annexb(&[2, 0, 0, 0, 0, 0, 0]).is_none());
    }

    #[test]
    fn byte_by_byte_garbage_never_panics() {
        let mut seed = 99u32;
        let mut a = AnnexB::default();
        let mut asm = Assembler::default();
        for _ in 0..200_000 {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
            let b = match (seed >> 16) % 8 {
                0..=3 => 0,
                4 => 1,
                _ => (seed >> 8) as u8,
            };
            for n in a.push(&[b], None) {
                let _ = asm.push(n);
            }
        }
    }
}

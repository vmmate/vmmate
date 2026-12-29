//! MPEG-1/MPEG-2 video elementary stream structure (no decoding): start codes, the sequence
//! header's picture size and frame rate, picture coding types, and splitting a byte stream into
//! access units (one coded picture each, with the sequence and GOP headers in front of it).
//! Written from ISO/IEC 11172-2 and 13818-2's syntax tables. Platform-independent, host-tested;
//! the DirectShow MPEG video decoder (`com::mpegdec`) and the native VideoToolbox decoder use it.
//!
//! Input is untrusted: every read is bounds-checked and an access unit is capped at
//! [`MAX_AU`] bytes (a larger one is dropped).

/// Start code values (the byte after 00 00 01).
pub const PICTURE: u8 = 0x00;
pub const SEQUENCE_HEADER: u8 = 0xb3;
pub const SEQUENCE_END: u8 = 0xb7;
pub const GOP: u8 = 0xb8;

/// Picture coding types.
pub const I_PICTURE: u8 = 1;
pub const P_PICTURE: u8 = 2;
pub const B_PICTURE: u8 = 3;

/// Largest access unit kept (a coded picture of a 4K MPEG-2 stream stays far below this).
pub const MAX_AU: usize = 8 << 20;
/// Largest picture side accepted.
pub const MAX_SIDE: u32 = 4096;

/// Frame rates by frame_rate_code (1-8): (numerator, denominator).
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

/// What a sequence header says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sequence {
    pub width: u32,
    pub height: u32,
    /// (numerator, denominator); None for a reserved code.
    pub rate: Option<(u32, u32)>,
    /// bit_rate_value in units of 400 bit/s (0x3ffff: variable).
    pub bit_rate: u32,
    /// The whole header's length in bytes from its start code (with quantiser matrices).
    pub len: usize,
}

/// Positions of start codes (index of the 00 00 01 prefix) in `b`.
pub fn start_codes(b: &[u8]) -> impl Iterator<Item = usize> + '_ {
    let mut i = 0usize;
    std::iter::from_fn(move || {
        while i + 3 < b.len() {
            if b[i] == 0 && b[i + 1] == 0 && b[i + 2] == 1 {
                let at = i;
                i += 3;
                return Some(at);
            }
            // skip ahead: a 1 at i+2 can only start a code at i+1 or later
            i += if b[i + 2] > 1 { 3 } else { 1 };
        }
        None
    })
}

/// Parses a sequence header starting at its start code.
pub fn parse_sequence(b: &[u8]) -> Option<Sequence> {
    if b.len() < 12 || b[..4] != [0, 0, 1, SEQUENCE_HEADER] {
        return None;
    }
    let width = ((b[4] as u32) << 4) | (b[5] as u32 >> 4);
    let height = (((b[5] & 0x0f) as u32) << 8) | b[6] as u32;
    let rate_code = (b[7] & 0x0f) as usize;
    let bit_rate = ((b[8] as u32) << 10) | ((b[9] as u32) << 2) | (b[10] as u32 >> 6);
    if width == 0 || height == 0 || width > MAX_SIDE || height > MAX_SIDE {
        return None;
    }
    // load_intra_quantiser_matrix (bit 1 of byte 11), then 64 bytes, then the non-intra flag
    let mut len = 12;
    let intra = b[11] & 0x02 != 0;
    let non_intra = if intra {
        len += 64;
        *b.get(len - 1)? & 0x01 != 0
    } else {
        b[11] & 0x01 != 0
    };
    if non_intra {
        len += 64;
    }
    if b.len() < len {
        return None;
    }
    Some(Sequence {
        width,
        height,
        rate: (1..=8).contains(&rate_code).then(|| RATES[rate_code - 1]),
        bit_rate,
        len,
    })
}

/// The picture coding type of the first picture in `au` (None: no picture header).
pub fn picture_type(au: &[u8]) -> Option<u8> {
    start_codes(au)
        .find(|&i| au.get(i + 3) == Some(&PICTURE))
        .and_then(|i| au.get(i + 5))
        .map(|b| (b >> 3) & 7)
        .filter(|t| (1..=4).contains(t))
}

/// The first sequence header in `b`.
pub fn find_sequence(b: &[u8]) -> Option<Sequence> {
    start_codes(b)
        .filter(|&i| b.get(i + 3) == Some(&SEQUENCE_HEADER))
        .find_map(|i| parse_sequence(&b[i..]))
}

/// Splits a video elementary stream into access units as bytes arrive: an access unit is
/// everything from the first header in front of a picture through that picture's slices.
/// Each input chunk may carry a time; an access unit takes the time of the chunk its picture
/// start code arrived in, once (later pictures from the same chunk get none).
#[derive(Default)]
pub struct AuSplitter {
    buf: Vec<u8>,
    /// Position in `buf` of the current access unit's picture start code, if seen.
    picture_at: Option<usize>,
    /// Bytes of `buf` already scanned for start codes.
    scanned: usize,
    /// The time of the chunk the current picture started in.
    au_time: Option<i64>,
    /// A time not yet given to a picture.
    pending_time: Option<i64>,
}

/// One complete access unit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccessUnit {
    pub data: Vec<u8>,
    pub time: Option<i64>,
}

impl AuSplitter {
    pub fn new() -> AuSplitter {
        AuSplitter::default()
    }

    /// Drops everything (flush, seek).
    pub fn reset(&mut self) {
        *self = AuSplitter::default();
    }

    /// Adds bytes; returns the access units completed by them.
    pub fn push(&mut self, data: &[u8], time: Option<i64>) -> Vec<AccessUnit> {
        let mut out = vec![];
        if time.is_some() {
            self.pending_time = time;
        }
        self.buf.extend_from_slice(data);
        // rescan from 3 bytes back: a start code may straddle chunks
        let from = self.scanned.saturating_sub(3);
        let codes: Vec<usize> = start_codes(&self.buf[from..]).map(|i| i + from).collect();
        let mut cut = 0usize; // start of the unit being built
        for at in codes {
            if at < self.scanned.saturating_sub(3) {
                continue;
            }
            let Some(&code) = self.buf.get(at + 3) else {
                break;
            };
            let ends_unit = matches!(code, PICTURE | SEQUENCE_HEADER | GOP | SEQUENCE_END);
            if ends_unit && self.picture_at.is_some() {
                // the current picture's data ends here
                let data = self.buf[cut..at].to_vec();
                if data.len() <= MAX_AU {
                    out.push(AccessUnit {
                        data,
                        time: self.au_time.take(),
                    });
                }
                cut = at;
                self.picture_at = None;
            }
            if code == PICTURE {
                self.picture_at = Some(at);
                self.au_time = self.pending_time.take();
            }
            if code == SEQUENCE_END && self.picture_at.is_none() {
                // nothing follows: drop the end code and anything before it with no picture
                cut = at + 4;
            }
        }
        self.buf.drain(..cut.min(self.buf.len()));
        self.picture_at = self.picture_at.map(|p| p - cut);
        self.scanned = self.buf.len();
        if self.buf.len() > MAX_AU {
            // an access unit too big to be real: drop it
            self.buf.clear();
            self.picture_at = None;
            self.scanned = 0;
        }
        out
    }

    /// The access unit in progress, if it has a picture (end of stream).
    pub fn finish(&mut self) -> Option<AccessUnit> {
        let r = self.picture_at.map(|_| AccessUnit {
            data: std::mem::take(&mut self.buf),
            time: self.au_time.take(),
        });
        self.reset();
        r
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // 32x24 at 25 fps, coded I P B P (ffmpeg testsrc2, our own clip)
    const FRAMES: &[u8] = include_bytes!("../tests/data/tiny.m1v");

    #[test]
    fn sequence_and_types() {
        let s = find_sequence(FRAMES).unwrap();
        assert_eq!((s.width, s.height, s.rate), (32, 24, Some((25, 1))));
        assert_eq!(s.len, 12);
        let mut sp = AuSplitter::new();
        let mut aus = sp.push(FRAMES, Some(100));
        aus.extend(sp.push(&[0, 0, 1, SEQUENCE_END], None));
        assert_eq!(aus.len(), 4);
        assert_eq!(aus[0].time, Some(100));
        assert_eq!(aus[1].time, None);
        let types: Vec<_> = aus.iter().map(|a| picture_type(&a.data)).collect();
        assert_eq!(
            types,
            [
                Some(I_PICTURE),
                Some(P_PICTURE),
                Some(B_PICTURE),
                Some(P_PICTURE)
            ]
        );
        assert_eq!(&aus[0].data[..4], &[0, 0, 1, SEQUENCE_HEADER]);
        assert!(sp.finish().is_none());
    }

    #[test]
    fn byte_by_byte_matches_whole() {
        let mut a = AuSplitter::new();
        let whole: Vec<_> = a.push(FRAMES, None).into_iter().map(|u| u.data).collect();
        let mut b = AuSplitter::new();
        let mut parts = vec![];
        for &x in FRAMES {
            parts.extend(b.push(&[x], None).into_iter().map(|u| u.data));
        }
        assert_eq!(whole, parts);
        assert_eq!(a.finish().map(|u| u.data), b.finish().map(|u| u.data));
    }

    #[test]
    fn garbage_never_panics() {
        let mut seed = 5u32;
        for round in 0..2000 {
            let mut v = FRAMES.to_vec();
            for _ in 0..(1 + round % 6) {
                seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
                let at = (seed >> 8) as usize % v.len();
                v[at] = (seed >> 16) as u8;
            }
            let mut sp = AuSplitter::new();
            for c in v.chunks(1 + round % 7) {
                for au in sp.push(c, Some(round as i64)) {
                    let _ = picture_type(&au.data);
                    let _ = find_sequence(&au.data);
                }
            }
            let _ = sp.finish();
            for i in 0..v.len() {
                let _ = parse_sequence(&v[i..]);
            }
        }
    }
}

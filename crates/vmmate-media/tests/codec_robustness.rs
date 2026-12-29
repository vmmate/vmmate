//! The built-in MPEG-2 and VP8 decoders on corrupted input: the small clips in tests/data
//! decode cleanly, then thousands of mutated copies (bytes flipped, runs zeroed, cut short) must
//! decode without a panic (the native side runs them under panic=abort) and keep every picture
//! within its declared size.

use vmmate_media::mpeg2dec::Mpeg2Decoder;
use vmmate_media::mpegvideo::AuSplitter;
use vmmate_media::vp8dec::Vp8Decoder;

const M2V: &[u8] = include_bytes!("data/tiny-mpeg2.m2v");
const IVF: &[u8] = include_bytes!("data/tiny-vp8.ivf");

fn ivf_frames(d: &[u8]) -> Vec<&[u8]> {
    let mut out = vec![];
    let mut at = d
        .get(6..8)
        .map_or(32, |h| u16::from_le_bytes([h[0], h[1]]) as usize);
    while at + 12 <= d.len() {
        let n = u32::from_le_bytes(d[at..at + 4].try_into().unwrap()) as usize;
        at += 12;
        let Some(f) = d.get(at..at + n) else { break };
        out.push(f);
        at += n;
    }
    out
}

fn mpeg2_pictures(es: &[u8]) -> usize {
    let mut d = Mpeg2Decoder::new();
    let mut split = AuSplitter::new();
    let mut aus = split.push(es, None);
    aus.extend(split.push(&[0, 0, 1, 0xb7], None));
    let mut n = 0;
    for au in aus {
        d.push(&au.data, None);
        while let Some(f) = d.pop() {
            assert!(f.y.len() >= f.stride * f.height as usize && f.width as usize <= f.stride);
            n += 1;
        }
    }
    d.drain();
    n + d.queued()
}

fn vp8_pictures(frames: &[Vec<u8>]) -> usize {
    let mut d = Vp8Decoder::new();
    let mut n = 0;
    for f in frames {
        d.push(f, None);
        while let Some(p) = d.pop() {
            assert!(p.y.len() >= p.stride * p.height as usize && p.width as usize <= p.stride);
            n += 1;
        }
    }
    n
}

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
}

fn mutate(r: &mut Rng, d: &mut Vec<u8>) {
    match r.below(4) {
        0 => {
            for _ in 0..1 + r.below(8) {
                let i = r.below(d.len());
                d[i] ^= 1 << r.below(8);
            }
        }
        1 => {
            let i = r.below(d.len());
            let n = r.below(64).min(d.len() - i);
            d[i..i + n].fill(if r.below(2) == 0 { 0 } else { 0xff });
        }
        2 => {
            let keep = r.below(d.len());
            d.truncate(keep.max(1));
        }
        _ => {
            let i = r.below(d.len());
            d[i] = r.next() as u8;
        }
    }
}

#[test]
fn clean_clips_decode() {
    assert_eq!(mpeg2_pictures(M2V), 12);
    let frames: Vec<Vec<u8>> = ivf_frames(IVF).into_iter().map(|f| f.to_vec()).collect();
    assert_eq!(vp8_pictures(&frames), 12);
}

/// cargo-fuzz finds, one file each (decoded without a panic).
#[test]
fn fuzz_regressions() {
    // a sequence header changing the size while a first field of the old size was in progress
    mpeg2_pictures(include_bytes!("data/regress/mpeg2-size-change.m2v"));
    // a sequence extension resizing the picture between its slices
    mpeg2_pictures(include_bytes!("data/regress/mpeg2-extension-resize.m2v"));
    // many sequence extensions, each scaling the frame rate
    mpeg2_pictures(include_bytes!("data/regress/mpeg2-rate-overflow.m2v"));
}

/// A sequence extension between two slices of one picture that changes the size (review find):
/// the picture's later slices are refused instead of written past the frame.
#[test]
fn sequence_extension_inside_a_picture() {
    let find = |d: &[u8], from: usize, code: &[u8]| {
        (from..d.len() - code.len())
            .find(|&i| d[i..i + 3] == [0, 0, 1] && d[i + 3..].starts_with(code))
    };
    let ext = find(M2V, 0, &[0xb5]).unwrap();
    assert_eq!(M2V[ext + 4] >> 4, 1, "sequence extension first");
    let ext_bytes = &M2V[ext..ext + 10];
    let second_slice = find(M2V, find(M2V, ext, &[0x01]).unwrap(), &[0x02]).unwrap();
    // horizontal_size_extension, progressive_sequence, vertical_size_extension; the slice that
    // follows moves to row 5, past the 96x64 frame in progress but inside the extended size
    for (byte, bits) in [(6, 0x80), (5, 0x08), (6, 0x20)] {
        let mut e = ext_bytes.to_vec();
        e[byte] ^= bits;
        let mut d = M2V[..second_slice].to_vec();
        d.extend_from_slice(&e);
        d.extend_from_slice(&M2V[second_slice..]);
        d[second_slice + e.len() + 3] = 0x05;
        mpeg2_pictures(&d);
    }
}

/// A key frame that changes the size but fails to decode, then an inter frame (review find):
/// the old size's references are gone, so the inter frame is refused.
#[test]
fn failed_resizing_key_frame() {
    let clean: Vec<Vec<u8>> = ivf_frames(IVF).into_iter().map(|f| f.to_vec()).collect();
    let mut small = clean[0].clone();
    let tag = u32::from_le_bytes([small[0], small[1], small[2], 0]) | 0x7ffff << 5;
    small[..3].copy_from_slice(&tag.to_le_bytes()[..3]);
    small[6..10].copy_from_slice(&[16, 0, 16, 0]);
    vp8_pictures(&[clean[0].clone(), small, clean[1].clone(), clean[2].clone()]);
}

#[test]
fn mutated_mpeg2_never_panics() {
    let mut r = Rng(0x9e37_79b9_7f4a_7c15);
    for _ in 0..3000 {
        let mut d = M2V.to_vec();
        for _ in 0..1 + r.below(3) {
            mutate(&mut r, &mut d);
        }
        mpeg2_pictures(&d);
    }
}

#[test]
fn mutated_vp8_never_panics() {
    let mut r = Rng(0x2545_f491_4f6c_dd1d);
    let clean: Vec<Vec<u8>> = ivf_frames(IVF).into_iter().map(|f| f.to_vec()).collect();
    for _ in 0..3000 {
        let mut frames = clean.clone();
        for _ in 0..1 + r.below(3) {
            let k = r.below(frames.len());
            mutate(&mut r, &mut frames[k]);
        }
        vp8_pictures(&frames);
    }
}

/// Writes bits most significant first.
struct BitWriter(Vec<u8>, u32);
impl BitWriter {
    fn put(&mut self, n: u32, v: u32) {
        for i in (0..n).rev() {
            if self.1.is_multiple_of(8) {
                self.0.push(0);
            }
            *self.0.last_mut().unwrap() |= (((v >> i) & 1) as u8) << (7 - self.1 % 8);
            self.1 += 1;
        }
    }
    fn code(&mut self, c: u8) {
        while !self.1.is_multiple_of(8) {
            self.put(1, 0);
        }
        self.0.extend_from_slice(&[0, 0, 1, c]);
        self.1 += 32;
    }
}

/// One 4080x2160 I picture whose single slice holds every macroblock, each block's DC
/// differential +2047 (dc_size 11): the intra DC predictor runs far past its legal 11-bit range.
/// Generated rather than stored: the stream is about 585 KB.
fn dc_overflow_stream() -> Vec<u8> {
    let mut w = BitWriter(vec![], 0);
    w.code(0xb3);
    w.put(12, 4080);
    w.put(12, 2160);
    w.put(4, 1);
    w.put(4, 3);
    w.put(18, 0x3ffff);
    w.put(1, 1);
    w.put(10, 0);
    w.put(3, 0); // constrained, no matrices
    w.code(0xb5);
    w.put(4, 1);
    w.put(8, 0x48);
    w.put(1, 1); // progressive_sequence
    w.put(2, 1); // 4:2:0
    w.put(4, 0);
    w.put(12, 0);
    w.put(1, 1);
    w.put(8, 0);
    w.put(1, 1);
    w.put(7, 0);
    w.code(0x00);
    w.put(10, 0);
    w.put(3, 1); // I
    w.put(16, 0xffff);
    w.put(1, 0);
    w.code(0xb5);
    w.put(4, 8);
    w.put(16, 0xffff);
    w.put(2, 0); // intra_dc_precision 8 bits
    w.put(2, 3); // frame picture
    w.put(1, 1);
    w.put(1, 1); // frame_pred_frame_dct
    w.put(5, 0);
    w.put(1, 1); // chroma_420_type
    w.put(1, 1); // progressive_frame
    w.put(1, 0);
    w.code(0x01);
    w.put(5, 1);
    w.put(1, 0);
    for _ in 0..255 * 135 {
        w.put(1, 1); // address increment 1
        w.put(1, 1); // intra
        for _ in 0..4 {
            w.put(9, 0x1ff); // dc_size_luminance 11
            w.put(11, 0x7ff);
            w.put(2, 0b10); // end of block
        }
        for _ in 0..2 {
            w.put(10, 0x3ff); // dc_size_chrominance 11
            w.put(11, 0x7ff);
            w.put(2, 0b10);
        }
    }
    w.code(0xb7);
    w.0
}

#[test]
fn intra_dc_predictor_overflow() {
    mpeg2_pictures(&dc_overflow_stream());
}

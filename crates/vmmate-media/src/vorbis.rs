//! Vorbis audio (WebM's and Matroska's older audio codec, VP8's usual partner): the three
//! headers of a Matroska track's CodecPrivate (Xiph lacing, RFC 9559 §6.2 / the Matroska codec
//! mappings) split and bounded here, the packets decoded by `lewton` 0.10.2 (pure Rust, MIT OR
//! Apache-2.0; already shipped by vmmate-mci). Output: mono or stereo interleaved float32 or
//! int16 at the stream's rate; 3 to 8 channel streams are downmixed from the Vorbis I channel
//! order (Vorbis I specification §4.3.9).
//!
//! The headers and packets come from an untrusted file and a panic aborts the process
//! (panic=abort): everything lewton is handed is bounded first (header sizes, channel count,
//! rate), lewton's sample-count helper is never called (it indexes the mode table unchecked), and
//! the output buffer is checked against the largest packet the stream can decode to before each
//! packet. The no-panic tests mutate real headers and packets.

use lewton::audio::{PreviousWindowRight, read_audio_packet_generic};
use lewton::header::{IdentHeader, SetupHeader, read_header_ident, read_header_setup};

/// Channels decoded at most (Vorbis allows 255; the Vorbis I order is defined up to 8).
pub const MAX_CHANNELS: u8 = 8;
/// Rates accepted (Hz).
pub const MAX_RATE: u32 = 384_000;
/// The most frames a packet decodes to in any stream: half the largest long block (2^13).
pub const MAX_PACKET_FRAMES: u32 = 4096;

/// The three headers of a Matroska Vorbis CodecPrivate: identification, comment, setup.
/// Xiph lacing: a byte holding the packet count minus one (2), the first two sizes as runs of
/// 255-valued bytes ended by a smaller one, the last packet the rest.
pub fn split_private(p: &[u8]) -> Option<[&[u8]; 3]> {
    let (&count, mut rest) = p.split_first()?;
    if count != 2 {
        return None;
    }
    let mut sizes = [0usize; 2];
    for s in &mut sizes {
        loop {
            let (&b, r) = rest.split_first()?;
            rest = r;
            *s += b as usize;
            if b != 255 {
                break;
            }
        }
    }
    let total = sizes[0].checked_add(sizes[1])?;
    if total > rest.len() || sizes[0] == 0 || sizes[1] == 0 || total == rest.len() {
        return None;
    }
    let (ident, r) = rest.split_at(sizes[0]);
    let (comment, setup) = r.split_at(sizes[1]);
    Some([ident, comment, setup])
}

/// The identification header's (channels, rate) when the track is one this decoder takes.
pub fn stream_layout(private: &[u8]) -> Option<(u32, u32)> {
    let [ident, comment, _] = split_private(private)?;
    let id = ident_header(ident)?;
    // the comment header's type byte (the decoder skips its contents)
    if comment.len() < 7 || &comment[..7] != b"\x03vorbis" {
        return None;
    }
    Some((id.audio_channels as u32, id.audio_sample_rate))
}

fn ident_header(b: &[u8]) -> Option<IdentHeader> {
    // the identification header is 30 bytes; anything far larger is not one
    if b.len() > 256 {
        return None;
    }
    let id = read_header_ident(b).ok()?;
    if id.audio_channels == 0
        || id.audio_channels > MAX_CHANNELS
        || id.audio_sample_rate == 0
        || id.audio_sample_rate > MAX_RATE
    {
        return None;
    }
    Some(id)
}

/// A Vorbis decoder.
pub struct Vorbis {
    ident: IdentHeader,
    setup: SetupHeader,
    pwr: PreviousWindowRight,
    /// Output channels (1 or 2).
    channels: u32,
    float: bool,
}

impl Vorbis {
    /// A decoder for a Matroska CodecPrivate, producing `channels` (1 or 2) interleaved channels
    /// of float32 (`float`) or int16.
    pub fn new(private: &[u8], channels: u32, float: bool) -> Option<Vorbis> {
        if !(1..=2).contains(&channels) || private.len() > crate::mkv::MAX_VORBIS_PRIVATE {
            return None;
        }
        let [ident, comment, setup] = split_private(private)?;
        let id = ident_header(ident)?;
        if comment.len() < 7 || &comment[..7] != b"\x03vorbis" {
            return None;
        }
        // lewton sizes its codebook tables from the header's fields unchecked (entries x
        // dimensions f32, up to terabytes): walk the codebooks first and refuse oversized ones
        if !vmmate_vorbishdr::setup_codebooks_fit(setup) {
            return None;
        }
        let setup =
            read_header_setup(setup, id.audio_channels, (id.blocksize_0, id.blocksize_1)).ok()?;
        Some(Vorbis {
            ident: id,
            setup,
            pwr: PreviousWindowRight::new(),
            channels,
            float,
        })
    }

    pub fn rate(&self) -> u32 {
        self.ident.audio_sample_rate
    }

    /// The stream's own channel count.
    pub fn stream_channels(&self) -> u32 {
        self.ident.audio_channels as u32
    }

    /// The most frames one packet decodes to: half the long block.
    pub fn max_frames(&self) -> usize {
        (1usize << self.ident.blocksize_1) / 2
    }

    /// The bytes one packet can decode to at most.
    pub fn max_output(&self) -> usize {
        self.max_frames() * self.channels as usize * if self.float { 4 } else { 2 }
    }

    /// Decodes one packet into `out`; the bytes written (0 for the first packet after a reset:
    /// Vorbis overlaps each packet with the previous one), None for a packet that does not
    /// decode. An `out` shorter than [`Vorbis::max_output`] is refused before decoding.
    pub fn decode(&mut self, packet: &[u8], out: &mut [u8]) -> Option<usize> {
        if out.len() < self.max_output() || packet.is_empty() {
            return None;
        }
        let pcm: Vec<Vec<f32>> =
            read_audio_packet_generic(&self.ident, &self.setup, packet, &mut self.pwr).ok()?;
        let frames = pcm.first().map_or(0, |c| c.len());
        if frames > self.max_frames() || pcm.len() != self.stream_channels() as usize {
            return None;
        }
        let mut written = 0;
        let mut put = |v: f32| {
            if self.float {
                out[written..written + 4].copy_from_slice(&v.to_le_bytes());
                written += 4;
            } else {
                let s = (v * 32768.0).round().clamp(-32768.0, 32767.0) as i16;
                out[written..written + 2].copy_from_slice(&s.to_le_bytes());
                written += 2;
            }
        };
        let weights = downmix(pcm.len());
        for i in 0..frames {
            let (mut l, mut r) = (0f32, 0f32);
            for (c, w) in pcm.iter().zip(weights) {
                let x = c.get(i).copied().unwrap_or(0.0);
                l += x * w.0;
                r += x * w.1;
            }
            if self.channels == 1 {
                put((l + r) * 0.5);
            } else {
                put(l);
                put(r);
            }
        }
        Some(written)
    }

    /// Forgets the overlap (flush, seek): the next packet decodes to nothing.
    pub fn reset(&mut self) {
        self.pwr = PreviousWindowRight::new();
    }
}

const C: f32 = std::f32::consts::FRAC_1_SQRT_2;

/// Per-channel (left, right) weights for a stream of `n` channels in the Vorbis I order,
/// normalised so a full-scale signal on every channel does not clip.
fn downmix(n: usize) -> &'static [(f32, f32)] {
    // the weights before normalisation: front 1, centre and surrounds 1/sqrt 2, LFE dropped
    const fn norm<const N: usize>(w: [(f32, f32); N]) -> [(f32, f32); N] {
        let mut sum = 0.0;
        let mut i = 0;
        while i < N {
            sum += w[i].0;
            i += 1;
        }
        let mut out = w;
        let mut i = 0;
        while i < N {
            out[i] = (w[i].0 / sum, w[i].1 / sum);
            i += 1;
        }
        out
    }
    static M1: [(f32, f32); 1] = [(1.0, 1.0)];
    static M2: [(f32, f32); 2] = [(1.0, 0.0), (0.0, 1.0)];
    // L C R
    static M3: [(f32, f32); 3] = norm([(1.0, 0.0), (C, C), (0.0, 1.0)]);
    // FL FR RL RR
    static M4: [(f32, f32); 4] = norm([(1.0, 0.0), (0.0, 1.0), (C, 0.0), (0.0, C)]);
    // FL C FR RL RR
    static M5: [(f32, f32); 5] = norm([(1.0, 0.0), (C, C), (0.0, 1.0), (C, 0.0), (0.0, C)]);
    // FL C FR RL RR LFE
    static M6: [(f32, f32); 6] = norm([
        (1.0, 0.0),
        (C, C),
        (0.0, 1.0),
        (C, 0.0),
        (0.0, C),
        (0.0, 0.0),
    ]);
    // FL C FR SL SR RC LFE
    static M7: [(f32, f32); 7] = norm([
        (1.0, 0.0),
        (C, C),
        (0.0, 1.0),
        (C, 0.0),
        (0.0, C),
        (0.5, 0.5),
        (0.0, 0.0),
    ]);
    // FL C FR SL SR RL RR LFE
    static M8: [(f32, f32); 8] = norm([
        (1.0, 0.0),
        (C, C),
        (0.0, 1.0),
        (C, 0.0),
        (0.0, C),
        (C, 0.0),
        (0.0, C),
        (0.0, 0.0),
    ]);
    match n {
        1 => &M1,
        2 => &M2,
        3 => &M3,
        4 => &M4,
        5 => &M5,
        6 => &M6,
        7 => &M7,
        _ => &M8,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mp4::Codec;

    /// The Vorbis track of the test clip: its CodecPrivate and packets.
    fn clip() -> (Vec<u8>, Vec<Vec<u8>>, &'static [u8]) {
        let f: &'static [u8] = include_bytes!("../tests/data/tiny-vp8-vorbis.webm");
        let m = crate::mkv::parse(&mut &f[..]).unwrap();
        let t = m
            .tracks
            .iter()
            .find(|t| matches!(&t.codec, Codec::Audio { wfx } if wfx[..2] == [0x71, 0x67]))
            .expect("a Vorbis track");
        let Codec::Audio { wfx } = &t.codec else {
            unreachable!()
        };
        let packets = t
            .samples
            .iter()
            .map(|s| f[s.offset as usize..][..s.size as usize].to_vec())
            .collect();
        (wfx[18..].to_vec(), packets, f)
    }

    #[test]
    fn decodes_the_clip() {
        let (private, packets, _) = clip();
        assert_eq!(stream_layout(&private), Some((2, 48000)));
        for (ch, float) in [(2, false), (1, true)] {
            let mut d = Vorbis::new(&private, ch, float).unwrap();
            let mut out = vec![0u8; d.max_output()];
            let mut frames = 0;
            let mut peak = 0f32;
            for (i, p) in packets.iter().enumerate() {
                let n = d.decode(p, &mut out).unwrap();
                if i == 0 {
                    assert_eq!(n, 0, "the first packet only primes the overlap");
                }
                let bytes = if float { 4 } else { 2 };
                frames += n / (bytes * ch as usize);
                for s in out[..n].chunks(bytes) {
                    let v = if float {
                        f32::from_le_bytes(s.try_into().unwrap())
                    } else {
                        i16::from_le_bytes(s.try_into().unwrap()) as f32 / 32768.0
                    };
                    peak = peak.max(v.abs());
                }
            }
            // a 1 s, 48 kHz sine: about 48000 frames, audible but not clipped
            assert!((40_000..=50_000).contains(&frames), "{frames} frames");
            assert!(peak > 0.05 && peak <= 1.0, "peak {peak}");
            // after a reset the next packet only primes again
            d.reset();
            assert_eq!(d.decode(&packets[5], &mut out), Some(0));
            assert!(d.decode(&packets[6], &mut out).unwrap() > 0);
            // a short output buffer is refused before decoding
            assert!(d.decode(&packets[7], &mut out[..16]).is_none());
        }
    }

    #[test]
    fn the_clips_setup_header_fits() {
        let (private, _, _) = clip();
        let [_, _, setup] = split_private(&private).unwrap();
        assert!(vmmate_vorbishdr::setup_codebooks_fit(setup));
    }

    #[test]
    fn structured_setup_fields_never_panic() {
        // the field values random byte mutation does not reach, through Vorbis::new
        let (private, _, _) = clip();
        let [ident, comment, _] = split_private(&private).unwrap();
        let vals = [
            0u64,
            1,
            2,
            16,
            17,
            255,
            4096,
            65535,
            65536,
            1 << 20,
            (1 << 24) - 1,
        ];
        for &dims in &vals {
            for &entries in &vals {
                for (ordered, lookup) in [(true, 0), (true, 1), (true, 2), (false, 1), (false, 2)] {
                    let setup = vmmate_vorbishdr::test_setup_book(
                        dims & 0xffff,
                        entries & 0xff_ffff,
                        ordered,
                        lookup,
                        15,
                        256,
                    );
                    let mut p = vec![2u8];
                    for len in [ident.len(), comment.len()] {
                        p.extend(std::iter::repeat_n(255u8, len / 255));
                        p.push((len % 255) as u8);
                    }
                    p.extend_from_slice(ident);
                    p.extend_from_slice(comment);
                    p.extend(&setup);
                    let _ = Vorbis::new(&p, 2, true);
                }
            }
        }
    }

    #[test]
    fn refuses_bad_headers() {
        let (private, _, _) = clip();
        assert!(split_private(&private).is_some());
        assert!(split_private(&[]).is_none());
        assert!(split_private(&[2, 255]).is_none());
        assert!(split_private(&[1, 3, 1, 2, 3]).is_none());
        // sizes past the end, an empty setup header
        assert!(split_private(&[2, 200, 1, 0]).is_none());
        assert!(split_private(&[2, 1, 1, 9, 9]).is_none());
        // surround output is not a layout this decoder writes
        assert!(Vorbis::new(&private, 3, false).is_none());
        let mut p = private.clone();
        // a comment header that is not one
        let [id, ..] = split_private(&private).unwrap();
        let at = 3 + id.len();
        p[at] = 5;
        assert!(Vorbis::new(&p, 2, false).is_none());
    }

    #[test]
    fn downmix_weights_do_not_clip() {
        for n in 1..=8 {
            let w = downmix(n);
            assert_eq!(w.len(), n);
            let l: f32 = w.iter().map(|x| x.0).sum();
            let r: f32 = w.iter().map(|x| x.1).sum();
            assert!(l <= 1.0001 && r <= 1.0001 && l > 0.99, "{n}: {l} {r}");
        }
    }

    /// Hostile headers and packets: decoded or refused, never a panic (panic=abort). The
    /// detached long run sets VMMATE_FUZZ_ROUNDS (release build).
    #[test]
    fn mutated_headers_and_packets_never_panic() {
        let (private, packets, _) = clip();
        let rounds: u32 = std::env::var("VMMATE_FUZZ_ROUNDS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(1500);
        let mut seed = 0x9e37_79b9u32;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed
        };
        let mut out = vec![0u8; 8192 * 2 * 4];
        for round in 0..rounds {
            let mut p = private.clone();
            if round % 3 != 0 {
                for _ in 0..(1 + next() % 6) {
                    let at = next() as usize % p.len();
                    p[at] = next() as u8;
                }
            }
            if round % 17 == 0 {
                p.truncate(next() as usize % p.len());
            }
            let _ = stream_layout(&p);
            let Some(mut d) = Vorbis::new(&p, 1 + round % 2, round % 4 == 0) else {
                continue;
            };
            let need = d.max_output();
            for (i, pk) in packets.iter().enumerate().take(24) {
                let mut pk = pk.clone();
                if (round as usize + i).is_multiple_of(2) && !pk.is_empty() {
                    for _ in 0..(1 + next() % 4) {
                        let at = next() as usize % pk.len();
                        pk[at] = next() as u8;
                    }
                }
                if round % 5 == 0 && i % 3 == 0 {
                    pk.truncate(next() as usize % (pk.len() + 1));
                }
                if let Some(n) = d.decode(&pk, &mut out[..need]) {
                    assert!(n <= need);
                }
            }
        }
    }
}

//! Ogg Vorbis tracks (lewton decodes): the stream's length from its last page, interleaved
//! 16-bit PCM out.

use crate::wav::Fmt;
use std::io::{self, Read, Seek, SeekFrom};

/// How far from the end of the file the last page is looked for.
const TAIL: u64 = 64 * 1024;

fn bad<E: std::fmt::Debug>(e: E) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("ogg: {e:?}"))
}

/// The granule position (samples per channel) of the last complete page before byte `size`: the
/// stream's length.
pub fn last_granule<R: Read + Seek>(r: &mut R, size: u64) -> io::Result<u64> {
    let from = size.saturating_sub(TAIL);
    r.seek(SeekFrom::Start(from))?;
    let mut buf = vec![];
    r.take(size - from).read_to_end(&mut buf)?;
    let mut best = None;
    let mut i = 0;
    while i + 27 <= buf.len() {
        if &buf[i..i + 4] == b"OggS" && buf[i + 4] == 0 {
            let segs = usize::from(buf[i + 26]);
            if i + 27 + segs <= buf.len() {
                let body: usize = buf[i + 27..i + 27 + segs]
                    .iter()
                    .map(|&b| usize::from(b))
                    .sum();
                let g = i64::from_le_bytes(buf[i + 6..i + 14].try_into().unwrap());
                // a complete page with a granule position (-1: no packet ends on this page)
                if i + 27 + segs + body <= buf.len() && g >= 0 {
                    best = Some(g as u64);
                }
            }
        }
        i += 1;
    }
    best.ok_or_else(|| bad("no complete page with a granule position in the last 64 KiB"))
}

/// The length of the file's first logical stream: the offset of the first page that begins a
/// stream (BOS) after a page that does not, or the whole file. A chained rip plays its first
/// stream only: lewton reads a chained stream's three headers unchecked mid-play (FZ2: an 82 GB
/// comment list) and changes the format the player opened waveOut with. Every `OggS` in the file
/// counts, also inside a page body, so the cut is never after a page lewton's reader would find.
/// Reads the whole file.
pub fn chain_end<R: Read + Seek>(r: &mut R) -> io::Result<u64> {
    r.seek(SeekFrom::Start(0))?;
    let mut buf = vec![0u8; 64 * 1024];
    let (mut base, mut len, mut data) = (0u64, 0usize, false);
    loop {
        let n = r.read(&mut buf[len..])?;
        len += n;
        let mut i = 0;
        while i + 6 <= len {
            if &buf[i..i + 5] == b"OggS\0" {
                if buf[i + 5] & 2 == 0 {
                    data = true;
                } else if data {
                    return Ok(base + i as u64);
                }
            }
            i += 1;
        }
        if n == 0 {
            return Ok(base + len as u64);
        }
        buf.copy_within(i..len, 0);
        base += i as u64;
        len -= i;
    }
}

/// `r` up to byte `end`: lewton and its page reader see the first logical stream as the file.
pub struct Bounded<R> {
    r: R,
    pos: u64,
    end: u64,
}

impl<R: Read + Seek> Bounded<R> {
    pub fn new(mut r: R, end: u64) -> io::Result<Self> {
        let pos = r.stream_position()?;
        Ok(Bounded { r, pos, end })
    }
}

impl<R: Read> Read for Bounded<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let k = (buf.len() as u64).min(self.end.saturating_sub(self.pos)) as usize;
        let n = self.r.read(&mut buf[..k])?;
        self.pos += n as u64;
        Ok(n)
    }
}

impl<R: Seek> Seek for Bounded<R> {
    fn seek(&mut self, p: SeekFrom) -> io::Result<u64> {
        let to = match p {
            SeekFrom::Start(n) => Some(n),
            SeekFrom::End(d) => self.end.checked_add_signed(d),
            SeekFrom::Current(d) => self.pos.checked_add_signed(d),
        }
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "seek before the start"))?;
        if to != self.pos {
            self.pos = self.r.seek(SeekFrom::Start(to))?;
        }
        Ok(self.pos)
    }
}

/// Reads the three header packets the way lewton's `read_headers` does (the first packet's
/// stream, through the same Ogg page reader) and checks the comment and setup headers before
/// lewton parses them: lewton sizes codebook tables and comment strings from their fields
/// unchecked (vmmate-vorbishdr). The reader comes back at its starting position.
fn checked_headers<R: Read + Seek>(mut r: R) -> io::Result<R> {
    let start = r.stream_position()?;
    let mut p = ::ogg::PacketReader::new(r);
    let ident = p.read_packet_expected().map_err(bad)?;
    let serial = ident.stream_serial();
    let mut next = || loop {
        let k = p.read_packet_expected().map_err(bad)?;
        if k.stream_serial() == serial {
            return Ok::<_, io::Error>(k);
        }
    };
    let comment = next()?;
    let setup = next()?;
    if !vmmate_vorbishdr::comment_fits(&comment.data) {
        return Err(bad("comment header lengths past the packet"));
    }
    if !vmmate_vorbishdr::setup_codebooks_fit(&setup.data) {
        return Err(bad("setup header codebooks out of bounds"));
    }
    let mut r = p.into_inner();
    r.seek(SeekFrom::Start(start))?;
    Ok(r)
}

/// A decoder positioned in a stream.
pub struct Decoder<R: Read + Seek> {
    r: lewton::inside_ogg::OggStreamReader<Bounded<R>>,
    pub fmt: Fmt,
    pending: Vec<i16>,
    used: usize,
}

impl<R: Read + Seek> Decoder<R> {
    /// A decoder for the stream in `r` up to byte `end` (`chain_end`), from `r`'s position.
    pub fn new(r: R, end: u64) -> io::Result<Self> {
        let r = checked_headers(Bounded::new(r, end)?)?;
        let r = lewton::inside_ogg::OggStreamReader::new(r).map_err(bad)?;
        let fmt = Fmt {
            rate: r.ident_hdr.audio_sample_rate,
            channels: u16::from(r.ident_hdr.audio_channels),
            bits: 16,
        };
        if !fmt.ok() {
            return Err(bad("unsupported channel count or rate"));
        }
        Ok(Decoder {
            r,
            fmt,
            pending: vec![],
            used: 0,
        })
    }

    /// Moves to `sample` (per channel), to the page that holds it: playback may start up to
    /// one page (typically well under 100 ms) early.
    pub fn seek(&mut self, sample: u64) -> io::Result<()> {
        self.pending.clear();
        self.used = 0;
        if sample > 0 {
            self.r.seek_absgp_pg(sample).map_err(bad)?;
        }
        Ok(())
    }

    /// Fills `out` with 16-bit little-endian interleaved samples; 0 at the end of the stream.
    pub fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let mut n = 0;
        while n + 2 <= out.len() {
            if self.used == self.pending.len() {
                match self.r.read_dec_packet_itl().map_err(bad)? {
                    Some(p) => {
                        self.pending = p;
                        self.used = 0;
                        continue;
                    }
                    None => break,
                }
            }
            let take = ((out.len() - n) / 2).min(self.pending.len() - self.used);
            for (d, s) in out[n..n + take * 2]
                .as_chunks_mut::<2>()
                .0
                .iter_mut()
                .zip(&self.pending[self.used..self.used + take])
            {
                *d = s.to_le_bytes();
            }
            self.used += take;
            n += take * 2;
        }
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn dec(f: &[u8]) -> io::Result<Decoder<Cursor<&[u8]>>> {
        Decoder::new(Cursor::new(f), chain_end(&mut Cursor::new(f))?)
    }

    fn page(granule: i64, body: &[u8]) -> Vec<u8> {
        let mut p = b"OggS\0\0".to_vec();
        p.extend_from_slice(&granule.to_le_bytes());
        p.extend_from_slice(&[0; 12]);
        p.push(1);
        p.push(body.len() as u8);
        p.extend_from_slice(body);
        p
    }

    #[test]
    fn last_page_granule() {
        let mut f = page(100, b"abc");
        f.extend(page(-1, b"x"));
        f.extend(page(4410, b"defg"));
        f.extend(&page(9999, b"truncated")[..30]); // incomplete: ignored
        assert_eq!(
            last_granule(&mut Cursor::new(&f), f.len() as u64).unwrap(),
            4410
        );
        assert!(last_granule(&mut Cursor::new(b"nothing here"), 12).is_err());
    }

    /// 1.5 s of a 440 Hz sine, 22,050 Hz stereo (ffmpeg's Vorbis encoder).
    const SINE: &[u8] = include_bytes!("../tests/data/sine.ogg");

    #[test]
    fn decodes_a_stream() {
        let n = last_granule(&mut Cursor::new(SINE), SINE.len() as u64).unwrap();
        assert!((33075..=33075 + 1024).contains(&n), "{n}"); // the encoder may not trim the last block
        let mut d = dec(SINE).unwrap();
        assert_eq!(
            d.fmt,
            Fmt {
                rate: 22050,
                channels: 2,
                bits: 16
            }
        );
        let mut out = vec![0u8; 4096 + 2]; // not a multiple of a packet
        let (mut total, mut peak) = (0usize, 0i16);
        loop {
            let k = d.read(&mut out).unwrap();
            if k == 0 {
                break;
            }
            peak = out[..k]
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| i16::from_le_bytes(*c))
                .fold(peak, |p, s| p.max(s));
            total += k;
        }
        assert!(
            (33075 * 4 - 4096..=(33075 + 1024) * 4).contains(&total),
            "{total}"
        );
        assert!(peak > 2000, "{peak}"); // ffmpeg's sine is at 1/8 of full scale
        // a seek lands on the page holding the sample, at or before it
        d.seek(22050).unwrap();
        assert!(d.read(&mut out).unwrap() > 0);
    }

    /// A game's .ogg is untrusted and a panic aborts the game (panic=abort): mutated and
    /// truncated streams must give an error or samples, never a panic.
    #[test]
    fn no_panic_on_mutated_streams() {
        let mut seed = 0x9e37_79b9u32;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed
        };
        let mut out = vec![0u8; 8192];
        for round in 0..3000 {
            let mut f = SINE.to_vec();
            for _ in 0..1 + next() % 6 {
                let i = next() as usize % f.len();
                f[i] = next() as u8;
            }
            if round % 3 == 0 {
                f.truncate(next() as usize % f.len());
            }
            let _ = last_granule(&mut Cursor::new(&f), f.len() as u64);
            let Ok(mut d) = dec(&f) else {
                continue;
            };
            for _ in 0..64 {
                match d.read(&mut out) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
            }
            let _ = d.seek(u64::from(next() % 40_000));
            let _ = d.read(&mut out);
        }
    }

    /// SINE with its comment or setup header replaced: a valid Ogg stream (pages and CRCs
    /// written by the ogg crate) carrying a hostile header.
    fn with_headers(comment: Option<&[u8]>, setup: Option<&[u8]>) -> Vec<u8> {
        let mut rd = ::ogg::PacketReader::new(Cursor::new(SINE));
        let mut w = ::ogg::PacketWriter::new(Cursor::new(Vec::new()));
        let mut i = 0;
        while let Ok(Some(pk)) = rd.read_packet() {
            let data: Box<[u8]> = match (i, comment, setup) {
                (1, Some(c), _) => c.into(),
                (2, _, Some(s)) => s.into(),
                _ => pk.data.clone().into(),
            };
            let end = if pk.last_in_stream() {
                ::ogg::PacketWriteEndInfo::EndStream
            } else if i < 3 || pk.last_in_page() {
                ::ogg::PacketWriteEndInfo::EndPage
            } else {
                ::ogg::PacketWriteEndInfo::NormalPacket
            };
            w.write_packet(data, pk.stream_serial(), end, pk.absgp_page())
                .unwrap();
            i += 1;
        }
        w.into_inner().into_inner()
    }

    #[test]
    fn hostile_headers_are_refused_before_lewton() {
        // the stream rebuilt unchanged still decodes
        assert!(dec(&with_headers(None, None)).is_ok());
        // a 4 GB vendor string (lewton: vec![0; vendor_length])
        let mut c = b"\x03vorbis".to_vec();
        c.extend(u32::MAX.to_le_bytes());
        c.extend([0; 8]);
        let f = with_headers(Some(&c), None);
        assert!(dec(&f).is_err());
        // a setup codebook of 65535 x (2^24 - 1) entries (lewton: ~4.4 TB of f32)
        let s = vmmate_vorbishdr::test_setup_book(65535, (1 << 24) - 1, true, 2, 0, 64);
        let f = with_headers(None, Some(&s));
        assert!(dec(&f).is_err());
    }

    /// SINE as one logical stream of `serial`, its comment header replaced by `comment`.
    fn stream(serial: u32, comment: Option<&[u8]>) -> Vec<u8> {
        let mut rd = ::ogg::PacketReader::new(Cursor::new(SINE));
        let mut pks = vec![];
        while let Ok(Some(pk)) = rd.read_packet() {
            pks.push(pk);
        }
        let mut w = ::ogg::PacketWriter::new(Cursor::new(Vec::new()));
        for (i, pk) in pks.iter().enumerate() {
            let data: Box<[u8]> = match (i, comment) {
                (1, Some(c)) => c.into(),
                _ => pk.data.clone().into(),
            };
            let end = if i + 1 == pks.len() {
                ::ogg::PacketWriteEndInfo::EndStream
            } else if i < 3 || pk.last_in_page() {
                ::ogg::PacketWriteEndInfo::EndPage
            } else {
                ::ogg::PacketWriteEndInfo::NormalPacket
            };
            w.write_packet(data, serial, end, pk.absgp_page()).unwrap();
        }
        w.into_inner().into_inner()
    }

    /// Fuzz regression: a chained rip whose second logical stream carries a hostile
    /// comment header (lewton read it unchecked when the play reached it: an 82 GB allocation,
    /// an abort in the game). The first stream plays, with its own length, and the track stays.
    #[test]
    fn chained_rip_plays_the_first_stream() {
        let mut c = b"\x03vorbis".to_vec();
        c.extend(u32::MAX.to_le_bytes());
        c.extend([0; 8]);
        let one = stream(1, None);
        let mut f = one.clone();
        f.extend(stream(2, Some(&c)));
        let end = chain_end(&mut Cursor::new(&f)).unwrap();
        assert_eq!(end, one.len() as u64);
        assert_eq!(chain_end(&mut Cursor::new(&one)).unwrap(), end);
        assert_eq!(
            last_granule(&mut Cursor::new(&f), end).unwrap(),
            last_granule(&mut Cursor::new(&one), end).unwrap()
        );
        let mut out = vec![0u8; 8192];
        let mut total = |d: &mut Decoder<Cursor<&[u8]>>| {
            let mut t = 0;
            loop {
                match d.read(&mut out).unwrap() {
                    0 => return t,
                    k => t += k,
                }
            }
        };
        let mut d = dec(&f).unwrap();
        let n = total(&mut d);
        assert_eq!(n, total(&mut dec(&one).unwrap()));
        assert!(n > 33075 * 4 - 4096, "{n}");
        d.seek(22050).unwrap();
        assert!(total(&mut d) > 0);
        // the track's file, as discovery and play open it (the scan cached per path)
        let dir = std::env::temp_dir().join(format!("vmmate-mci-ogg-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("Track02.ogg");
        std::fs::write(&path, &f).unwrap();
        let kind = crate::disc::FileKind::Ogg;
        let frames = crate::source::frames(&path, &kind).unwrap();
        assert_eq!(
            frames,
            crate::msf::samples_to_frames(
                last_granule(&mut Cursor::new(&one), end).unwrap(),
                22050
            )
        );
        assert_eq!(crate::source::frames(&path, &kind).unwrap(), frames);
        let mut s = crate::source::Pcm::open(&path, &kind, 75).unwrap();
        assert!(s.read(&mut out).unwrap() > 0);
        drop(s);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The vendored crates' overflow fixes (third_party/*/VMMATE-PATCH.md), through this
    /// decoder. Each aborted under debug assertions with the crates.io copy.
    #[test]
    fn fz2_lewton_ogg_regress() {
        // ogg seek_absgp: the first page's sequence number above the last one's
        // (seq_of(end_pg) - seq_of(begin_pg)); the page CRC rewritten to match
        fn crc(p: &[u8]) -> u32 {
            let mut c = 0u32;
            for &b in p {
                c ^= u32::from(b) << 24;
                for _ in 0..8 {
                    c = if c & 0x8000_0000 != 0 {
                        (c << 1) ^ 0x04c1_1db7
                    } else {
                        c << 1
                    };
                }
            }
            c
        }
        let mut f = SINE.to_vec();
        let segs = usize::from(f[26]);
        let len = 27
            + segs
            + f[27..27 + segs]
                .iter()
                .map(|&b| usize::from(b))
                .sum::<usize>();
        f[18..22].copy_from_slice(&1000u32.to_le_bytes());
        f[22..26].fill(0);
        let k = crc(&f[..len]);
        f[22..26].copy_from_slice(&k.to_le_bytes());
        let mut d = dec(&f).unwrap();
        let _ = d.seek(22050);
        let mut out = vec![0u8; 8192];
        let _ = d.read(&mut out);
        // lewton render_point (floor 1 y0 - off, y0 + off): regression inputs, Matroska
        // layout (0x02, u16 LE CodecPrivate length, Xiph-laced headers, u16 LE length-prefixed
        // packets) rewritten as an Ogg stream
        for b in [
            &include_bytes!("../tests/data/lewton-floor1-add.bin")[..],
            include_bytes!("../tests/data/lewton-floor1-sub.bin"),
        ] {
            let rest = &b[1..];
            let n = usize::from(u16::from_le_bytes([rest[0], rest[1]])).min(rest.len() - 2);
            let (private, mut packets) = rest[2..].split_at(n);
            let mut sizes = [0usize; 2];
            let mut at = 1;
            for s in &mut sizes {
                while private[at] == 255 {
                    *s += 255;
                    at += 1;
                }
                *s += usize::from(private[at]);
                at += 1;
            }
            let (ident, h) = private[at..].split_at(sizes[0]);
            let (comment, setup) = h.split_at(sizes[1]);
            let mut w = ::ogg::PacketWriter::new(Cursor::new(Vec::new()));
            for h in [ident, comment, setup] {
                w.write_packet(h.into(), 7, ::ogg::PacketWriteEndInfo::EndPage, 0)
                    .unwrap();
            }
            let mut gp = 0;
            while packets.len() >= 2 {
                let l = usize::from(u16::from_le_bytes([packets[0], packets[1]]))
                    .min(packets.len() - 2);
                gp += 64;
                w.write_packet(
                    packets[2..2 + l].into(),
                    7,
                    ::ogg::PacketWriteEndInfo::EndPage,
                    gp,
                )
                .unwrap();
                packets = &packets[2 + l..];
            }
            let f = w.into_inner().into_inner();
            let mut d = dec(&f).expect("the regress inputs have valid headers");
            while let Ok(k) = d.read(&mut out) {
                if k == 0 {
                    break;
                }
            }
        }
    }

    #[test]
    fn not_vorbis() {
        let f = page(0, b"\x01notvorbis");
        assert!(dec(&f).is_err());
    }
}

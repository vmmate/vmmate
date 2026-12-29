//! RIFF WAVE headers (PCM only): where the samples are and in which format.

use std::io::{self, Read, Seek, SeekFrom};

/// A PCM format waveOut plays as is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fmt {
    pub rate: u32,
    pub channels: u16,
    pub bits: u16,
}

impl Fmt {
    /// Red Book CD audio.
    pub const CD: Fmt = Fmt {
        rate: 44100,
        channels: 2,
        bits: 16,
    };

    pub fn block(&self) -> u32 {
        u32::from(self.channels) * u32::from(self.bits / 8)
    }

    /// Formats this device plays: 8 or 16 bits, mono or stereo, 8-192 kHz.
    pub fn ok(&self) -> bool {
        matches!(self.bits, 8 | 16)
            && matches!(self.channels, 1 | 2)
            && (8000..=192_000).contains(&self.rate)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Wav {
    pub fmt: Fmt,
    /// Byte offset of the first sample.
    pub data: u64,
    /// Bytes of whole sample frames in the data chunk (clipped to the file).
    pub len: u64,
}

impl Wav {
    pub fn samples(&self) -> u64 {
        self.len / u64::from(self.fmt.block())
    }
}

fn bad(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what.to_string())
}

const WAVE_FORMAT_PCM: u16 = 1;
const WAVE_FORMAT_EXTENSIBLE: u16 = 0xfffe;
/// At most this many chunks are skipped looking for "fmt " and "data".
const MAX_CHUNKS: usize = 256;

/// Reads a WAVE header. `size` is the file's length (the data chunk is clipped to it).
pub fn parse<R: Read + Seek>(r: &mut R, size: u64) -> io::Result<Wav> {
    let mut h = [0u8; 12];
    r.seek(SeekFrom::Start(0))?;
    r.read_exact(&mut h)?;
    if &h[0..4] != b"RIFF" || &h[8..12] != b"WAVE" {
        return Err(bad("not a RIFF WAVE file"));
    }
    let mut at = 12u64;
    let mut fmt = None;
    for _ in 0..MAX_CHUNKS {
        let mut c = [0u8; 8];
        r.seek(SeekFrom::Start(at))?;
        if r.read_exact(&mut c).is_err() {
            break;
        }
        let len = u64::from(u32::from_le_bytes(c[4..8].try_into().unwrap()));
        let body = at + 8;
        match &c[0..4] {
            b"fmt " => {
                if len < 16 {
                    return Err(bad("short fmt chunk"));
                }
                let mut f = [0u8; 40];
                let n = len.min(40) as usize;
                r.read_exact(&mut f[..n])?;
                let mut tag = u16::from_le_bytes([f[0], f[1]]);
                if tag == WAVE_FORMAT_EXTENSIBLE && n >= 26 {
                    // the sub-format GUID's first two bytes are the format tag
                    tag = u16::from_le_bytes([f[24], f[25]]);
                }
                if tag != WAVE_FORMAT_PCM {
                    return Err(bad("not PCM"));
                }
                let v = Fmt {
                    channels: u16::from_le_bytes([f[2], f[3]]),
                    rate: u32::from_le_bytes(f[4..8].try_into().unwrap()),
                    bits: u16::from_le_bytes([f[14], f[15]]),
                };
                if !v.ok() {
                    return Err(bad("unsupported PCM format"));
                }
                fmt = Some(v);
            }
            b"data" => {
                let fmt = fmt.ok_or_else(|| bad("data before fmt"))?;
                let avail = size.saturating_sub(body);
                let len = len.min(avail);
                let len = len - len % u64::from(fmt.block());
                return Ok(Wav {
                    fmt,
                    data: body,
                    len,
                });
            }
            _ => {}
        }
        at = body + len + (len & 1);
        if at >= size {
            break;
        }
    }
    Err(bad("no data chunk"))
}

#[cfg(test)]
pub(crate) fn make(fmt: Fmt, samples: &[u8]) -> Vec<u8> {
    let mut v = b"RIFF\0\0\0\0WAVE".to_vec();
    v.extend_from_slice(b"LIST\x04\0\0\0abcd");
    v.extend_from_slice(b"fmt \x10\0\0\0");
    v.extend_from_slice(&1u16.to_le_bytes());
    v.extend_from_slice(&fmt.channels.to_le_bytes());
    v.extend_from_slice(&fmt.rate.to_le_bytes());
    v.extend_from_slice(&(fmt.rate * fmt.block()).to_le_bytes());
    v.extend_from_slice(&(fmt.block() as u16).to_le_bytes());
    v.extend_from_slice(&fmt.bits.to_le_bytes());
    v.extend_from_slice(b"data");
    v.extend_from_slice(&(samples.len() as u32).to_le_bytes());
    v.extend_from_slice(samples);
    let n = (v.len() - 8) as u32;
    v[4..8].copy_from_slice(&n.to_le_bytes());
    v
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn parses_pcm() {
        let f = make(Fmt::CD, &[0u8; 2352 * 3 + 2]);
        let w = parse(&mut Cursor::new(&f), f.len() as u64).unwrap();
        assert_eq!(w.fmt, Fmt::CD);
        assert_eq!(w.data, 12 + 12 + 24 + 8);
        assert_eq!(w.len, 2352 * 3); // the odd half frame is dropped
        assert_eq!(w.samples(), 588 * 3);
    }

    #[test]
    fn clips_to_file() {
        let mut f = make(
            Fmt {
                rate: 22050,
                channels: 1,
                bits: 8,
            },
            &[0u8; 100],
        );
        f.truncate(f.len() - 50);
        let w = parse(&mut Cursor::new(&f), f.len() as u64).unwrap();
        assert_eq!(w.len, 50);
    }

    #[test]
    fn rejects() {
        assert!(parse(&mut Cursor::new(b"RIFX0000WAVE"), 12).is_err());
        let mut f = make(Fmt::CD, &[0; 4]);
        f[20 + 12] = 2; // ADPCM tag
        assert!(parse(&mut Cursor::new(&f), f.len() as u64).is_err());
        let f = make(
            Fmt {
                rate: 44100,
                channels: 6,
                bits: 16,
            },
            &[0; 12],
        );
        assert!(parse(&mut Cursor::new(&f), f.len() as u64).is_err());
        assert!(parse(&mut Cursor::new(b"RIFF\0\0\0\0WAVE"), 12).is_err());
    }

    #[test]
    fn no_panic_on_garbage() {
        let base = make(Fmt::CD, &[1; 64]);
        let mut seed = 0x1234_5678u32;
        for _ in 0..20000 {
            let mut f = base.clone();
            for _ in 0..4 {
                seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
                let i = (seed >> 8) as usize % f.len();
                f[i] = (seed >> 3) as u8;
            }
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
            f.truncate((seed >> 4) as usize % (f.len() + 1));
            if let Ok(w) = parse(&mut Cursor::new(&f), f.len() as u64) {
                assert!(w.data + w.len <= f.len() as u64);
                assert!(w.fmt.ok());
            }
        }
    }
}

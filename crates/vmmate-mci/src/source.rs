//! PCM from a track's file, from a given frame on.

use crate::disc::FileKind;
use crate::msf::{BYTES_PER_FRAME, frames_to_samples, samples_to_frames};
use crate::ogg;
use crate::wav::{self, Fmt};
use std::collections::HashMap;
use std::fs::File;
use std::io::{self, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::SystemTime;

pub enum Pcm {
    /// Raw sectors or WAVE samples: a byte range of the file.
    Bytes {
        r: BufReader<File>,
        left: u64,
        fmt: Fmt,
    },
    Ogg(Box<ogg::Decoder<BufReader<File>>>),
}

impl Pcm {
    /// The file's audio from `frame` (CD frames into its stream) on.
    pub fn open(path: &Path, kind: &FileKind, frame: u64) -> io::Result<Pcm> {
        let f = File::open(path)?;
        let size = f.metadata()?.len();
        let mut r = BufReader::with_capacity(64 * 1024, f);
        match kind {
            FileKind::Raw { byte_offset } => {
                let at =
                    byte_offset.saturating_add(frame.saturating_mul(u64::from(BYTES_PER_FRAME)));
                r.seek(SeekFrom::Start(at.min(size)))?;
                Ok(Pcm::Bytes {
                    r,
                    left: size.saturating_sub(at),
                    fmt: Fmt::CD,
                })
            }
            FileKind::Wav => {
                let w = wav::parse(&mut r, size)?;
                let skip =
                    frames_to_samples(frame, w.fmt.rate).saturating_mul(u64::from(w.fmt.block()));
                let skip = skip.min(w.len);
                r.seek(SeekFrom::Start(w.data + skip))?;
                Ok(Pcm::Bytes {
                    r,
                    left: w.len - skip,
                    fmt: w.fmt,
                })
            }
            FileKind::Ogg => {
                let end = ogg_end(path, r.get_mut(), size)?;
                r.seek(SeekFrom::Start(0))?;
                let mut d = ogg::Decoder::new(r, end)?;
                d.seek(frames_to_samples(frame, d.fmt.rate))?;
                Ok(Pcm::Ogg(Box::new(d)))
            }
        }
    }

    pub fn fmt(&self) -> Fmt {
        match self {
            Pcm::Bytes { fmt, .. } => *fmt,
            Pcm::Ogg(d) => d.fmt,
        }
    }

    /// Fills `out` (whole sample frames); 0 at the end.
    pub fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let block = self.fmt().block() as usize;
        let want = out.len() - out.len() % block;
        match self {
            Pcm::Bytes { r, left, .. } => {
                let n = (want as u64).min(*left) as usize;
                let mut got = 0;
                while got < n {
                    match r.read(&mut out[got..n])? {
                        0 => break,
                        k => got += k,
                    }
                }
                *left -= got as u64;
                Ok(got - got % block)
            }
            Pcm::Ogg(d) => d.read(&mut out[..want]),
        }
    }
}

/// The end of an Ogg file's first logical stream (`ogg::chain_end`, which reads the whole file),
/// scanned once per path, size and modification time: discovery and every play or seek open it.
fn ogg_end(path: &Path, f: &mut File, size: u64) -> io::Result<u64> {
    type Ends = HashMap<PathBuf, (u64, Option<SystemTime>, u64)>;
    static ENDS: LazyLock<Mutex<Ends>> = LazyLock::new(Mutex::default);
    let mtime = f.metadata()?.modified().ok();
    if let Some(&(s, m, end)) = ENDS.lock().unwrap_or_else(|e| e.into_inner()).get(path)
        && (s, m) == (size, mtime)
    {
        return Ok(end);
    }
    let end = ogg::chain_end(f)?;
    ENDS.lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(path.to_path_buf(), (size, mtime, end));
    Ok(end)
}

/// A whole file's length in CD frames.
pub fn frames(path: &Path, kind: &FileKind) -> io::Result<u64> {
    let mut f = File::open(path)?;
    let size = f.metadata()?.len();
    match kind {
        FileKind::Raw { byte_offset } => {
            Ok(size.saturating_sub(*byte_offset) / u64::from(BYTES_PER_FRAME))
        }
        FileKind::Wav => {
            let w = wav::parse(&mut BufReader::new(&mut f), size)?;
            Ok(samples_to_frames(w.samples(), w.fmt.rate))
        }
        FileKind::Ogg => {
            let end = ogg_end(path, &mut f, size)?;
            f.seek(SeekFrom::Start(0))?;
            let d = ogg::Decoder::new(BufReader::new(&mut f), end)?;
            let rate = d.fmt.rate;
            drop(d);
            Ok(samples_to_frames(ogg::last_granule(&mut f, end)?, rate))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str, data: &[u8]) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("vmmate-mci-src-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let p = d.join(name);
        std::fs::write(&p, data).unwrap();
        p
    }

    #[test]
    fn wav_from_a_frame() {
        let fmt = Fmt {
            rate: 22050,
            channels: 1,
            bits: 16,
        };
        let samples: Vec<u8> = (0..22050u32 * 2)
            .flat_map(|i| (i as u16).to_le_bytes())
            .collect();
        let p = tmp("a.wav", &wav::make(fmt, &samples));
        assert_eq!(frames(&p, &FileKind::Wav).unwrap(), 150);
        let mut s = Pcm::open(&p, &FileKind::Wav, 75).unwrap();
        assert_eq!(s.fmt(), fmt);
        let mut b = [0u8; 4];
        assert_eq!(s.read(&mut b).unwrap(), 4);
        assert_eq!(u16::from_le_bytes([b[0], b[1]]), 22050);
        let mut rest = vec![0u8; 1 << 20];
        assert_eq!(s.read(&mut rest).unwrap(), 22050 * 2 - 4);
        assert_eq!(s.read(&mut rest).unwrap(), 0);
        // past the end: nothing, no error
        let mut s = Pcm::open(&p, &FileKind::Wav, 10_000).unwrap();
        assert_eq!(s.read(&mut rest).unwrap(), 0);
    }

    #[test]
    fn raw_sectors() {
        let data: Vec<u8> = (0..2352 * 4).map(|i| (i / 2352) as u8).collect();
        let p = tmp("a.bin", &data);
        let k = FileKind::Raw { byte_offset: 2352 };
        assert_eq!(frames(&p, &k).unwrap(), 3);
        let mut s = Pcm::open(&p, &k, 1).unwrap();
        let mut b = vec![0u8; 2352 * 8 + 3];
        assert_eq!(s.read(&mut b).unwrap(), 2352 * 2);
        assert_eq!(b[0], 2);
        assert_eq!(b[2352], 3);
    }
}

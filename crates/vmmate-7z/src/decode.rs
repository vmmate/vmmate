//! Builds the streaming decoder graph for one folder: coders wired by bind pairs, leaves
//! reading packed streams straight from the archive source.

use std::io::{self, Read};
use std::sync::Arc;

use crate::bcj2::Bcj2Reader;
use crate::filters::{Arm64, BcjX86, Delta, Exact, FilterReader};
use crate::header::Folder;
use crate::lzma::{Lzma2Reader, LzmaReader};
use crate::{Error, Result, Source};

pub(crate) type BoxRead = Box<dyn Read + Send>;

/// Reads `[pos, end)` of the source.
pub(crate) struct PackReader {
    src: Arc<dyn Source>,
    pos: u64,
    end: u64,
}

impl Read for PackReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.pos >= self.end || buf.is_empty() {
            return Ok(0);
        }
        let want = (buf.len() as u64).min(self.end - self.pos) as usize;
        let n = self.src.read_at(&mut buf[..want], self.pos)?;
        let n = n.min(want);
        self.pos += n as u64;
        Ok(n)
    }
}

/// Coder methods we know by id.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    Copy,
    Lzma,
    Lzma2,
    BcjX86,
    Bcj2,
    Delta,
    Arm64,
}

pub(crate) fn method_of(id: &[u8]) -> Result<Method> {
    Ok(match id {
        [0x00] => Method::Copy,
        [0x03, 0x01, 0x01] => Method::Lzma,
        [0x21] => Method::Lzma2,
        [0x03, 0x03, 0x01, 0x03] | [0x04] => Method::BcjX86,
        [0x03, 0x03, 0x01, 0x1B] => Method::Bcj2,
        [0x03] => Method::Delta,
        [0x0A] => Method::Arm64,
        [0x06, 0xF1, 0x07, 0x01] => {
            return Err(Error::Unsupported("AES-encrypted archive (refused)".into()));
        }
        other => {
            return Err(Error::Unsupported(format!(
                "coder method {}",
                method_name(other)
            )));
        }
    })
}

/// Human-readable method name for reports.
pub fn method_name(id: &[u8]) -> String {
    let known = match id {
        [0x00] => "Copy",
        [0x03, 0x01, 0x01] => "LZMA",
        [0x21] => "LZMA2",
        [0x03, 0x03, 0x01, 0x03] | [0x04] => "BCJ",
        [0x03, 0x03, 0x01, 0x1B] => "BCJ2",
        [0x03] => "Delta",
        [0x0A] => "ARM64",
        [0x06, 0xF1, 0x07, 0x01] => "AES",
        [0x03, 0x04, 0x01] => "PPMD",
        [0x04, 0x01, 0x08] => "Deflate",
        [0x04, 0x02, 0x02] => "BZip2",
        _ => "",
    };
    let hex: String = id.iter().map(|b| format!("{b:02X}")).collect();
    if known.is_empty() {
        hex
    } else {
        format!("{known}({hex})")
    }
}

/// Bytes of dictionary window a folder will allocate (for budgeting).
pub(crate) fn folder_memory(f: &Folder) -> u64 {
    let mut out_base = 0usize;
    let mut total = 0u64;
    for c in &f.coders {
        let size = f.unpack_sizes.get(out_base).copied().unwrap_or(0);
        let dict = match method_of(&c.id) {
            Ok(Method::Lzma) if c.props.len() >= 5 => {
                u32::from_le_bytes([c.props[1], c.props[2], c.props[3], c.props[4]]) as u64
            }
            Ok(Method::Lzma2) => c
                .props
                .first()
                .and_then(|&p| crate::lzma::lzma2_dict_size(p).ok())
                .unwrap_or(0),
            _ => 0,
        };
        total += crate::lzma::window_size(dict, size) as u64 + (1 << 16);
        out_base += c.num_out;
    }
    total
}

struct Builder<'a> {
    folder: &'a Folder,
    src: Arc<dyn Source>,
    /// Absolute offset of each of this folder's pack streams.
    pack: Vec<(u64, u64)>,
    max_dict: u64,
    used_out: Vec<bool>,
}

impl Builder<'_> {
    /// Coder index and its first input index for output stream `out`.
    fn coder_for_out(&self, out: usize) -> Result<(usize, usize)> {
        let (mut ib, mut ob) = (0usize, 0usize);
        for (ci, c) in self.folder.coders.iter().enumerate() {
            if out >= ob && out < ob + c.num_out {
                if c.num_out != 1 {
                    return Err(Error::Unsupported("coder with several outputs".into()));
                }
                return Ok((ci, ib));
            }
            ib += c.num_in;
            ob += c.num_out;
        }
        Err(Error::Corrupt("folder: output stream out of range".into()))
    }

    fn input(&mut self, in_idx: usize) -> Result<BoxRead> {
        if let Some(&(_, out)) = self.folder.bind_pairs.iter().find(|&&(i, _)| i == in_idx) {
            return self.output(out);
        }
        let j = self
            .folder
            .packed
            .iter()
            .position(|&p| p == in_idx)
            .ok_or_else(|| Error::Corrupt("folder: unbound coder input".into()))?;
        let (pos, size) = self.pack[j];
        Ok(Box::new(PackReader {
            src: self.src.clone(),
            pos,
            end: pos + size,
        }))
    }

    fn output(&mut self, out: usize) -> Result<BoxRead> {
        if out >= self.used_out.len() || self.used_out[out] {
            return Err(Error::Corrupt("folder: coder graph has a cycle".into()));
        }
        self.used_out[out] = true;
        let (ci, first_in) = self.coder_for_out(out)?;
        let coder = &self.folder.coders[ci];
        let size = self.folder.unpack_sizes[out];
        let method = method_of(&coder.id)?;
        let want_in = if method == Method::Bcj2 { 4 } else { 1 };
        if coder.num_in != want_in {
            return Err(Error::Corrupt(format!(
                "{}: expected {want_in} inputs",
                method_name(&coder.id)
            )));
        }
        let props = coder.props.clone();
        let max_dict = self.max_dict;
        let r: BoxRead = match method {
            Method::Copy => Box::new(self.input(first_in)?),
            Method::Lzma => Box::new(LzmaReader::new(
                self.input(first_in)?,
                &props,
                size,
                max_dict,
            )?),
            Method::Lzma2 => Box::new(Lzma2Reader::new(
                self.input(first_in)?,
                &props,
                size,
                max_dict,
            )?),
            Method::BcjX86 => {
                if !props.is_empty() && props.len() != 4 {
                    return Err(Error::Corrupt("BCJ: bad properties".into()));
                }
                let start = props
                    .get(..4)
                    .map_or(0, |p| u32::from_le_bytes([p[0], p[1], p[2], p[3]]));
                Box::new(FilterReader::new(
                    self.input(first_in)?,
                    BcjX86::new(false, start),
                ))
            }
            Method::Arm64 => {
                if !props.is_empty() && props.len() != 4 {
                    return Err(Error::Corrupt("ARM64: bad properties".into()));
                }
                let start = props
                    .get(..4)
                    .map_or(0, |p| u32::from_le_bytes([p[0], p[1], p[2], p[3]]));
                if start & 3 != 0 {
                    return Err(Error::Corrupt("ARM64: unaligned start offset".into()));
                }
                Box::new(FilterReader::new(
                    self.input(first_in)?,
                    Arm64::new(false, start),
                ))
            }
            Method::Delta => {
                let dist = *props
                    .first()
                    .ok_or_else(|| Error::Corrupt("Delta: no properties".into()))?;
                Box::new(FilterReader::new(
                    self.input(first_in)?,
                    Delta::new(false, dist as usize + 1),
                ))
            }
            Method::Bcj2 => {
                let main = self.input(first_in)?;
                let call = self.input(first_in + 1)?;
                let jump = self.input(first_in + 2)?;
                let rc = self.input(first_in + 3)?;
                Box::new(Bcj2Reader::new(main, call, jump, rc, size))
            }
        };
        Ok(Box::new(Exact::new(r, size, "coder output")))
    }
}

/// A reader producing the folder's unpacked bytes.
pub(crate) fn folder_reader(
    src: Arc<dyn Source>,
    folder: &Folder,
    pack: Vec<(u64, u64)>,
    max_dict: u64,
) -> Result<BoxRead> {
    let outs: usize = folder.coders.iter().map(|c| c.num_out).sum();
    if folder.unpack_sizes.len() != outs || pack.len() != folder.packed.len() {
        return Err(Error::Corrupt("folder: stream counts mismatch".into()));
    }
    let mut b = Builder {
        folder,
        src,
        pack,
        max_dict,
        used_out: vec![false; outs],
    };
    b.output(folder.main_out())
}

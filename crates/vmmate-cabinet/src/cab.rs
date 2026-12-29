// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-cabinet/LICENSE)
//! Cabinet (MSCF) structures over an in-memory image, and the CFDATA checksum.

use crate::lzx::{self, Lzx};

pub const COMP_MASK: u16 = 0x000f;
pub const COMP_NONE: u16 = 0;
pub const COMP_MSZIP: u16 = 1;
pub const COMP_QUANTUM: u16 = 2;
pub const COMP_LZX: u16 = 3;

const FLAG_PREV: u16 = 1;
const FLAG_NEXT: u16 = 2;
const FLAG_RESERVE: u16 = 4;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    Truncated,
    NotCabinet,
    Checksum,
    Unsupported(u16),
    Lzx(lzx::Error),
}

impl From<lzx::Error> for Error {
    fn from(e: lzx::Error) -> Self {
        Error::Lzx(e)
    }
}

#[derive(Debug, Clone)]
pub struct Folder {
    pub data_offset: u32,
    pub blocks: u16,
    pub comp: u16,
}

#[derive(Debug, Clone)]
pub struct File {
    pub size: u32,
    pub folder_offset: u32,
    pub folder: u16,
    pub date: u16,
    pub time: u16,
    pub attribs: u16,
    pub name: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct Cabinet {
    pub flags: u16,
    pub set_id: u16,
    pub index: u16,
    pub folder_resv: u8,
    pub data_resv: u8,
    pub folders: Vec<Folder>,
    pub files: Vec<File>,
}

fn u16_at(d: &[u8], o: usize) -> Result<u16, Error> {
    d.get(o..o + 2)
        .map(|s| u16::from_le_bytes([s[0], s[1]]))
        .ok_or(Error::Truncated)
}

fn u32_at(d: &[u8], o: usize) -> Result<u32, Error> {
    d.get(o..o + 4)
        .map(|s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
        .ok_or(Error::Truncated)
}

fn cstr_at(d: &[u8], o: usize) -> Result<(Vec<u8>, usize), Error> {
    let rest = d.get(o..).ok_or(Error::Truncated)?;
    let n = rest.iter().position(|&c| c == 0).ok_or(Error::Truncated)?;
    Ok((rest[..n].to_vec(), o + n + 1))
}

impl Cabinet {
    pub fn parse(d: &[u8]) -> Result<Self, Error> {
        if d.get(..4) != Some(b"MSCF") {
            return Err(Error::NotCabinet);
        }
        let coff_files = u32_at(d, 16)? as usize;
        let nfolders = u16_at(d, 26)?;
        let nfiles = u16_at(d, 28)?;
        let flags = u16_at(d, 30)?;
        let set_id = u16_at(d, 32)?;
        let index = u16_at(d, 34)?;
        let mut o = 36;
        let (mut folder_resv, mut data_resv) = (0u8, 0u8);
        if flags & FLAG_RESERVE != 0 {
            let hdr_resv = u16_at(d, o)? as usize;
            folder_resv = *d.get(o + 2).ok_or(Error::Truncated)?;
            data_resv = *d.get(o + 3).ok_or(Error::Truncated)?;
            o += 4 + hdr_resv;
        }
        for flag in [FLAG_PREV, FLAG_NEXT] {
            if flags & flag != 0 {
                o = cstr_at(d, o)?.1;
                o = cstr_at(d, o)?.1;
            }
        }
        let mut folders = Vec::with_capacity(nfolders as usize);
        for _ in 0..nfolders {
            folders.push(Folder {
                data_offset: u32_at(d, o)?,
                blocks: u16_at(d, o + 4)?,
                comp: u16_at(d, o + 6)?,
            });
            o += 8 + folder_resv as usize;
        }
        let mut files = Vec::with_capacity(nfiles as usize);
        let mut o = coff_files;
        for _ in 0..nfiles {
            let (name, next) = cstr_at(d, o + 16)?;
            files.push(File {
                size: u32_at(d, o)?,
                folder_offset: u32_at(d, o + 4)?,
                folder: u16_at(d, o + 8)?,
                date: u16_at(d, o + 10)?,
                time: u16_at(d, o + 12)?,
                attribs: u16_at(d, o + 14)?,
                name,
            });
            o = next;
        }
        Ok(Cabinet {
            flags,
            set_id,
            index,
            folder_resv,
            data_resv,
            folders,
            files,
        })
    }
}

/// The CFDATA checksum as cabinet.dll computes it.
pub fn checksum(data: &[u8], mut csum: u32) -> u32 {
    let (chunks, rest) = data.as_chunks::<4>();
    for c in chunks {
        csum ^= u32::from_le_bytes(*c);
    }
    let mut ul = 0u32;
    for &b in rest {
        ul = (ul << 8) | u32::from(b);
    }
    csum ^ ul
}

/// Decodes every CFDATA block of folder `f` of an in-memory cabinet, handing each frame to `sink`.
/// `cache` keeps one LZX decoder across folders.
pub fn decode_folder(
    d: &[u8],
    cab: &Cabinet,
    f: &Folder,
    cache: &mut Option<Lzx>,
    mut sink: impl FnMut(&[u8]),
) -> Result<u64, Error> {
    let comp = f.comp & COMP_MASK;
    let mut lzx = match comp {
        COMP_LZX => {
            let w = u32::from((f.comp >> 8) & 0x1f);
            match cache {
                Some(l) => l.reset(w)?,
                None => *cache = Some(Lzx::new(w)?),
            }
            cache.as_mut()
        }
        COMP_NONE => None,
        other => return Err(Error::Unsupported(other)),
    };
    let mut out = vec![0u8; lzx::FRAME];
    let mut o = f.data_offset as usize;
    let mut total = 0u64;
    for _ in 0..f.blocks {
        let csum = u32_at(d, o)?;
        let clen = u16_at(d, o + 4)? as usize;
        let ulen = u16_at(d, o + 6)? as usize;
        let start = o + 8 + cab.data_resv as usize;
        let input = d.get(start..start + clen).ok_or(Error::Truncated)?;
        if csum != 0 && csum != checksum(&d[o + 4..o + 8], checksum(input, 0)) {
            return Err(Error::Checksum);
        }
        if ulen > lzx::FRAME {
            return Err(Error::Lzx(lzx::Error::DataFormat));
        }
        match lzx.as_deref_mut() {
            Some(l) => {
                l.decode_frame(input, &mut out[..ulen])?;
                sink(&out[..ulen]);
            }
            None => {
                if clen != ulen {
                    return Err(Error::Lzx(lzx::Error::IllegalData));
                }
                sink(input);
            }
        }
        total += ulen as u64;
        o = start + clen;
    }
    Ok(total)
}

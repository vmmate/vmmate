//! 7z header parsing: start header, (encoded) header, streams info, folders, substreams,
//! files info. Every count read from the archive is bounded before it sizes an allocation.

use crate::{Error, Limits, Result};

pub(crate) const SIGNATURE: [u8; 6] = [b'7', b'z', 0xBC, 0xAF, 0x27, 0x1C];
pub(crate) const START_HEADER_SIZE: u64 = 32;

mod id {
    pub const END: u64 = 0x00;
    pub const HEADER: u64 = 0x01;
    pub const ARCHIVE_PROPERTIES: u64 = 0x02;
    pub const ADDITIONAL_STREAMS_INFO: u64 = 0x03;
    pub const MAIN_STREAMS_INFO: u64 = 0x04;
    pub const FILES_INFO: u64 = 0x05;
    pub const PACK_INFO: u64 = 0x06;
    pub const UNPACK_INFO: u64 = 0x07;
    pub const SUBSTREAMS_INFO: u64 = 0x08;
    pub const SIZE: u64 = 0x09;
    pub const CRC: u64 = 0x0A;
    pub const FOLDER: u64 = 0x0B;
    pub const CODERS_UNPACK_SIZE: u64 = 0x0C;
    pub const NUM_UNPACK_STREAM: u64 = 0x0D;
    pub const EMPTY_STREAM: u64 = 0x0E;
    pub const EMPTY_FILE: u64 = 0x0F;
    pub const ANTI: u64 = 0x10;
    pub const NAME: u64 = 0x11;
    pub const MTIME: u64 = 0x14;
    pub const WIN_ATTRIBUTES: u64 = 0x15;
    pub const ENCODED_HEADER: u64 = 0x17;
}

/// Parsed 32-byte start header.
#[derive(Debug, Clone, Copy)]
pub(crate) struct StartHeader {
    pub next_offset: u64,
    pub next_size: u64,
    pub next_crc: u32,
}

/// Validate a start header (signature, version, CRC). `bytes` must be 32 bytes.
pub(crate) fn parse_start_header(bytes: &[u8]) -> Option<StartHeader> {
    if bytes.len() < 32 || bytes[..6] != SIGNATURE || bytes[6] != 0 {
        return None;
    }
    let crc = u32::from_le_bytes(bytes[8..12].try_into().ok()?);
    if crate::crc32::crc32(&bytes[12..32]) != crc {
        return None;
    }
    Some(StartHeader {
        next_offset: u64::from_le_bytes(bytes[12..20].try_into().ok()?),
        next_size: u64::from_le_bytes(bytes[20..28].try_into().ok()?),
        next_crc: u32::from_le_bytes(bytes[28..32].try_into().ok()?),
    })
}

#[derive(Debug, Clone)]
pub struct Coder {
    pub id: Vec<u8>,
    pub num_in: usize,
    pub num_out: usize,
    pub props: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct Folder {
    pub coders: Vec<Coder>,
    /// (in_index, out_index): coder input `in_index` is fed by coder output `out_index`.
    pub bind_pairs: Vec<(usize, usize)>,
    /// Coder input indices fed by packed streams, in pack-stream order.
    pub packed: Vec<usize>,
    /// Unpacked size of every coder output.
    pub unpack_sizes: Vec<u64>,
    pub crc: Option<u32>,
    /// Index of this folder's first pack stream.
    pub first_pack: usize,
}

impl Folder {
    pub fn main_out(&self) -> usize {
        (0..self.unpack_sizes.len())
            .find(|o| !self.bind_pairs.iter().any(|&(_, bo)| bo == *o))
            .unwrap_or(0)
    }

    pub fn unpack_size(&self) -> u64 {
        self.unpack_sizes.get(self.main_out()).copied().unwrap_or(0)
    }
}

#[derive(Debug, Clone, Default)]
pub(crate) struct StreamsInfo {
    pub pack_pos: u64,
    pub pack_sizes: Vec<u64>,
    pub folders: Vec<Folder>,
    /// Per folder: (size, crc) of each substream.
    pub substreams: Vec<Vec<(u64, Option<u32>)>>,
}

/// One archive entry.
#[derive(Debug, Clone)]
pub struct Entry {
    pub name: String,
    pub is_dir: bool,
    pub has_stream: bool,
    pub is_anti: bool,
    pub size: u64,
    pub crc: Option<u32>,
    pub attributes: Option<u32>,
    /// Windows FILETIME (100 ns since 1601).
    pub mtime: Option<u64>,
    /// (folder, substream index within folder) for entries with data.
    pub location: Option<(usize, usize)>,
}

pub(crate) struct Cursor<'a> {
    b: &'a [u8],
    p: usize,
}

fn bad(msg: &str) -> Error {
    Error::Corrupt(format!("header: {msg}"))
}

impl<'a> Cursor<'a> {
    pub(crate) fn new(b: &'a [u8]) -> Self {
        Cursor { b, p: 0 }
    }

    fn remaining(&self) -> usize {
        self.b.len() - self.p
    }

    fn byte(&mut self) -> Result<u8> {
        let v = *self.b.get(self.p).ok_or_else(|| bad("truncated"))?;
        self.p += 1;
        Ok(v)
    }

    fn bytes(&mut self, n: usize) -> Result<&'a [u8]> {
        if n > self.remaining() {
            return Err(bad("truncated"));
        }
        let s = &self.b[self.p..self.p + n];
        self.p += n;
        Ok(s)
    }

    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(
            self.bytes(4)?.try_into().map_err(|_| bad("u32"))?,
        ))
    }

    fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(
            self.bytes(8)?.try_into().map_err(|_| bad("u64"))?,
        ))
    }

    /// 7z variable-length number.
    fn num(&mut self) -> Result<u64> {
        let first = self.byte()?;
        let mut mask = 0x80u8;
        let mut v = 0u64;
        for i in 0..8 {
            if first & mask == 0 {
                let hi = (first & mask.wrapping_sub(1)) as u64;
                return Ok(v | (hi << (8 * i)));
            }
            v |= (self.byte()? as u64) << (8 * i);
            mask >>= 1;
        }
        Ok(v)
    }

    /// A count that will size an allocation: must be <= `max` and plausible given the
    /// remaining bytes (`min_bytes_each` per item).
    fn count(&mut self, max: usize, min_bytes_each: usize) -> Result<usize> {
        let n = self.num()?;
        if n > max as u64 {
            return Err(Error::Limit(format!(
                "header count {n} exceeds limit {max}"
            )));
        }
        let n = n as usize;
        if min_bytes_each > 0 && n.saturating_mul(min_bytes_each) > self.remaining() {
            return Err(bad("count larger than remaining header"));
        }
        Ok(n)
    }

    fn expect(&mut self, want: u64) -> Result<()> {
        let got = self.num()?;
        if got != want {
            return Err(bad(&format!("expected property {want:#x}, got {got:#x}")));
        }
        Ok(())
    }

    fn bit_vector(&mut self, n: usize) -> Result<Vec<bool>> {
        let bytes = self.bytes(n.div_ceil(8))?;
        Ok((0..n)
            .map(|i| bytes[i / 8] & (0x80 >> (i % 8)) != 0)
            .collect())
    }

    /// "allAreDefined" byte followed by an optional bit vector.
    fn defined_vector(&mut self, n: usize) -> Result<Vec<bool>> {
        if self.byte()? != 0 {
            Ok(vec![true; n])
        } else {
            self.bit_vector(n)
        }
    }

    fn digests(&mut self, n: usize) -> Result<Vec<Option<u32>>> {
        let defined = self.defined_vector(n)?;
        defined
            .into_iter()
            .map(|d| if d { self.u32().map(Some) } else { Ok(None) })
            .collect()
    }

    fn skip_data(&mut self) -> Result<()> {
        let n = self.num()?;
        if n > self.remaining() as u64 {
            return Err(bad("property size beyond header"));
        }
        self.p += n as usize;
        Ok(())
    }
}

const MAX_CODERS: usize = 32;
const MAX_STREAMS_PER_CODER: usize = 32;

fn read_folder(c: &mut Cursor) -> Result<Folder> {
    let num_coders = c.count(MAX_CODERS, 1)?;
    if num_coders == 0 {
        return Err(bad("folder without coders"));
    }
    let mut coders = Vec::with_capacity(num_coders);
    let (mut total_in, mut total_out) = (0usize, 0usize);
    for _ in 0..num_coders {
        let flags = c.byte()?;
        if flags & 0x80 != 0 {
            return Err(Error::Unsupported("7z alternative coder methods".into()));
        }
        let id = c.bytes((flags & 0x0F) as usize)?.to_vec();
        let (num_in, num_out) = if flags & 0x10 != 0 {
            (
                c.count(MAX_STREAMS_PER_CODER, 0)?,
                c.count(MAX_STREAMS_PER_CODER, 0)?,
            )
        } else {
            (1, 1)
        };
        let props = if flags & 0x20 != 0 {
            let n = c.count(1 << 16, 1)?;
            c.bytes(n)?.to_vec()
        } else {
            Vec::new()
        };
        total_in += num_in;
        total_out += num_out;
        coders.push(Coder {
            id,
            num_in,
            num_out,
            props,
        });
    }
    if total_out == 0 {
        return Err(bad("folder without outputs"));
    }
    let num_bind = total_out - 1;
    if num_bind > total_in {
        return Err(bad("more bind pairs than inputs"));
    }
    let mut bind_pairs = Vec::with_capacity(num_bind);
    for _ in 0..num_bind {
        let i = c.num()?;
        let o = c.num()?;
        if i >= total_in as u64 || o >= total_out as u64 {
            return Err(bad("bind pair index out of range"));
        }
        let (i, o) = (i as usize, o as usize);
        if bind_pairs.iter().any(|&(bi, bo)| bi == i || bo == o) {
            return Err(bad("duplicate bind pair"));
        }
        bind_pairs.push((i, o));
    }
    let num_packed = total_in - num_bind;
    if num_packed == 0 {
        return Err(bad("folder without packed streams"));
    }
    let mut packed = Vec::with_capacity(num_packed);
    if num_packed == 1 {
        let free = (0..total_in)
            .find(|i| !bind_pairs.iter().any(|&(bi, _)| bi == *i))
            .ok_or_else(|| bad("no free input"))?;
        packed.push(free);
    } else {
        for _ in 0..num_packed {
            let i = c.num()?;
            if i >= total_in as u64 {
                return Err(bad("packed stream index out of range"));
            }
            let i = i as usize;
            if packed.contains(&i) || bind_pairs.iter().any(|&(bi, _)| bi == i) {
                return Err(bad("packed stream index reused"));
            }
            packed.push(i);
        }
    }
    Ok(Folder {
        coders,
        bind_pairs,
        packed,
        unpack_sizes: Vec::new(),
        crc: None,
        first_pack: 0,
    })
}

pub(crate) fn read_streams_info(c: &mut Cursor, limits: &Limits) -> Result<StreamsInfo> {
    let mut si = StreamsInfo::default();
    let mut t = c.num()?;
    if t == id::PACK_INFO {
        si.pack_pos = c.num()?;
        let n = c.count(limits.max_files.max(1024), 1)?;
        loop {
            let a = c.num()?;
            match a {
                id::END => break,
                id::SIZE => si.pack_sizes = (0..n).map(|_| c.num()).collect::<Result<_>>()?,
                id::CRC => {
                    c.digests(n)?;
                }
                _ => c.skip_data()?,
            }
        }
        if si.pack_sizes.len() != n {
            return Err(bad("pack sizes missing"));
        }
        t = c.num()?;
    }
    if t == id::UNPACK_INFO {
        c.expect(id::FOLDER)?;
        let nf = c.count(limits.max_files.max(1024), 2)?;
        if c.byte()? != 0 {
            return Err(Error::Unsupported("external folder data".into()));
        }
        let mut pack_index = 0usize;
        for _ in 0..nf {
            let mut f = read_folder(c)?;
            f.first_pack = pack_index;
            pack_index += f.packed.len();
            si.folders.push(f);
        }
        c.expect(id::CODERS_UNPACK_SIZE)?;
        for f in &mut si.folders {
            let outs: usize = f.coders.iter().map(|c| c.num_out).sum();
            f.unpack_sizes = (0..outs).map(|_| c.num()).collect::<Result<_>>()?;
        }
        loop {
            let a = c.num()?;
            match a {
                id::END => break,
                id::CRC => {
                    let d = c.digests(nf)?;
                    for (f, crc) in si.folders.iter_mut().zip(d) {
                        f.crc = crc;
                    }
                }
                _ => c.skip_data()?,
            }
        }
        if pack_index > si.pack_sizes.len() {
            return Err(bad("folders reference missing pack streams"));
        }
        t = c.num()?;
    }
    // Default substreams: one per folder, carrying the folder CRC.
    si.substreams = si
        .folders
        .iter()
        .map(|f| vec![(f.unpack_size(), f.crc)])
        .collect();
    if t == id::SUBSTREAMS_INFO {
        let nf = si.folders.len();
        let mut counts = vec![1usize; nf];
        t = c.num()?;
        if t == id::NUM_UNPACK_STREAM {
            let mut total = 0usize;
            for n in counts.iter_mut() {
                *n = c.count(limits.max_files, 0)?;
                total = total.saturating_add(*n);
            }
            if total > limits.max_files {
                return Err(Error::Limit(format!("{total} streams exceed file limit")));
            }
            t = c.num()?;
        }
        let mut sizes: Vec<Vec<u64>> = Vec::with_capacity(nf);
        let have_sizes = t == id::SIZE;
        for (fi, &n) in counts.iter().enumerate() {
            let fsize = si.folders[fi].unpack_size();
            let mut v = Vec::with_capacity(n.min(c.remaining() + 1));
            if n == 0 {
                sizes.push(v);
                continue;
            }
            let mut sum = 0u64;
            if have_sizes {
                for _ in 1..n {
                    let s = c.num()?;
                    sum = sum
                        .checked_add(s)
                        .ok_or_else(|| bad("substream size overflow"))?;
                    v.push(s);
                }
            } else if n > 1 {
                return Err(bad("substream sizes missing"));
            }
            if sum > fsize {
                return Err(bad("substreams larger than folder"));
            }
            v.push(fsize - sum);
            sizes.push(v);
        }
        if have_sizes {
            t = c.num()?;
        }
        // CRCs: needed for every substream except single-substream folders with a CRC.
        let mut crcs: Vec<Vec<Option<u32>>> = counts
            .iter()
            .zip(&si.folders)
            .map(|(&n, f)| {
                if n == 1 && f.crc.is_some() {
                    vec![f.crc]
                } else {
                    vec![None; n]
                }
            })
            .collect();
        loop {
            match t {
                id::END => break,
                id::CRC => {
                    let need: usize = counts
                        .iter()
                        .zip(&si.folders)
                        .map(|(&n, f)| if n == 1 && f.crc.is_some() { 0 } else { n })
                        .sum();
                    let d = c.digests(need)?;
                    let mut it = d.into_iter();
                    for (fi, &n) in counts.iter().enumerate() {
                        if n == 1 && si.folders[fi].crc.is_some() {
                            continue;
                        }
                        for slot in crcs[fi].iter_mut() {
                            *slot = it.next().flatten();
                        }
                    }
                }
                _ => c.skip_data()?,
            }
            t = c.num()?;
        }
        si.substreams = sizes
            .into_iter()
            .zip(crcs)
            .map(|(s, cr)| s.into_iter().zip(cr).collect())
            .collect();
        t = c.num()?;
    }
    if t != id::END {
        return Err(bad("streams info not terminated"));
    }
    Ok(si)
}

/// Parsed top-level header.
pub(crate) struct Header {
    pub streams: StreamsInfo,
    pub entries: Vec<Entry>,
}

/// Result of reading the next header: either the real header or an encoded one.
pub(crate) enum NextHeader {
    Plain(Header),
    Encoded(StreamsInfo),
}

pub(crate) fn read_next_header(b: &[u8], limits: &Limits) -> Result<NextHeader> {
    let mut c = Cursor::new(b);
    match c.num()? {
        id::HEADER => Ok(NextHeader::Plain(read_header(&mut c, limits)?)),
        id::ENCODED_HEADER => Ok(NextHeader::Encoded(read_streams_info(&mut c, limits)?)),
        other => Err(bad(&format!("unknown header type {other:#x}"))),
    }
}

fn utf16_names(data: &[u8], n: usize, limits: &Limits) -> Result<Vec<String>> {
    let mut names = Vec::with_capacity(n.min(data.len() / 2 + 1));
    let mut units: Vec<u16> = Vec::new();
    for ch in data.chunks(2) {
        if ch.len() != 2 {
            return Err(bad("odd name data"));
        }
        let u = u16::from_le_bytes([ch[0], ch[1]]);
        if u == 0 {
            if names.len() == n {
                return Err(bad("too many names"));
            }
            let s = String::from_utf16(&units).map_err(|_| bad("name is not valid UTF-16"))?;
            names.push(s);
            units.clear();
        } else {
            if units.len() >= limits.max_name_len {
                return Err(Error::Limit(format!(
                    "name longer than {} units",
                    limits.max_name_len
                )));
            }
            units.push(u);
        }
    }
    if !units.is_empty() || names.len() != n {
        return Err(bad("name count mismatch"));
    }
    Ok(names)
}

fn read_header(c: &mut Cursor, limits: &Limits) -> Result<Header> {
    let mut t = c.num()?;
    if t == id::ARCHIVE_PROPERTIES {
        loop {
            if c.num()? == id::END {
                break;
            }
            c.skip_data()?;
        }
        t = c.num()?;
    }
    if t == id::ADDITIONAL_STREAMS_INFO {
        return Err(Error::Unsupported("additional streams info".into()));
    }
    let mut streams = StreamsInfo::default();
    if t == id::MAIN_STREAMS_INFO {
        streams = read_streams_info(c, limits)?;
        t = c.num()?;
    }
    let mut entries = Vec::new();
    if t == id::FILES_INFO {
        let n = c.count(limits.max_files, 0)?;
        if n > c.remaining() {
            return Err(bad("file count larger than header"));
        }
        let mut empty_stream = vec![false; n];
        let mut empty_file: Vec<bool> = Vec::new();
        let mut anti: Vec<bool> = Vec::new();
        let mut names: Vec<String> = Vec::new();
        let mut mtimes: Vec<Option<u64>> = vec![None; n];
        let mut attrs: Vec<Option<u32>> = vec![None; n];
        loop {
            let prop = c.num()?;
            if prop == id::END {
                break;
            }
            let size = c.num()?;
            if size > c.remaining() as u64 {
                return Err(bad("file property beyond header"));
            }
            let data = c.bytes(size as usize)?;
            let mut pc = Cursor::new(data);
            let num_empty = empty_stream.iter().filter(|&&e| e).count();
            match prop {
                id::EMPTY_STREAM => empty_stream = pc.bit_vector(n)?,
                id::EMPTY_FILE => empty_file = pc.bit_vector(num_empty)?,
                id::ANTI => anti = pc.bit_vector(num_empty)?,
                id::NAME => {
                    if pc.byte()? != 0 {
                        return Err(Error::Unsupported("external names".into()));
                    }
                    names = utf16_names(&data[1..], n, limits)?;
                }
                id::MTIME => {
                    let def = pc.defined_vector(n)?;
                    if pc.byte()? != 0 {
                        return Err(Error::Unsupported("external times".into()));
                    }
                    for (i, d) in def.into_iter().enumerate() {
                        if d {
                            mtimes[i] = Some(pc.u64()?);
                        }
                    }
                }
                id::WIN_ATTRIBUTES => {
                    let def = pc.defined_vector(n)?;
                    if pc.byte()? != 0 {
                        return Err(Error::Unsupported("external attributes".into()));
                    }
                    for (i, d) in def.into_iter().enumerate() {
                        if d {
                            attrs[i] = Some(pc.u32()?);
                        }
                    }
                }
                _ => {} // CTime/ATime/StartPos/Dummy/unknown: ignored.
            }
        }
        if names.len() != n {
            return Err(bad("entries without names"));
        }
        // Map entries with data onto substreams in folder order.
        let mut slots = streams
            .substreams
            .iter()
            .enumerate()
            .flat_map(|(fi, subs)| subs.iter().enumerate().map(move |(si, s)| (fi, si, *s)));
        let mut empty_idx = 0usize;
        for (i, name) in names.into_iter().enumerate() {
            let mut e = Entry {
                name,
                is_dir: false,
                has_stream: !empty_stream[i],
                is_anti: false,
                size: 0,
                crc: None,
                attributes: attrs[i],
                mtime: mtimes[i],
                location: None,
            };
            if e.has_stream {
                let (fi, si, (size, crc)) =
                    slots.next().ok_or_else(|| bad("more files than streams"))?;
                e.size = size;
                e.crc = crc;
                e.location = Some((fi, si));
            } else {
                let is_empty_file = empty_file.get(empty_idx).copied().unwrap_or(false);
                e.is_anti = anti.get(empty_idx).copied().unwrap_or(false);
                e.is_dir = !is_empty_file;
                empty_idx += 1;
            }
            if let Some(a) = e.attributes
                && a & 0x10 != 0
                && !e.has_stream
            {
                e.is_dir = true;
            }
            entries.push(e);
        }
        if slots.next().is_some() {
            return Err(bad("more streams than files"));
        }
        t = c.num()?;
    } else if streams.substreams.iter().any(|s| !s.is_empty()) {
        return Err(bad("streams without file info"));
    }
    if t != id::END {
        return Err(bad("header not terminated"));
    }
    Ok(Header { streams, entries })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers() {
        let cases: &[(&[u8], u64)] = &[
            (&[0x00], 0),
            (&[0x7F], 0x7F),
            (&[0x80, 0x80], 0x80),
            (&[0xBF, 0xFF], 0x3FFF),
            (&[0xC0, 0x00, 0x40], 0x4000),
            (&[0xFF, 1, 2, 3, 4, 5, 6, 7, 8], 0x0807_0605_0403_0201),
        ];
        for (bytes, want) in cases {
            assert_eq!(Cursor::new(bytes).num().unwrap(), *want, "{bytes:?}");
        }
        assert!(Cursor::new(&[0x80]).num().is_err());
    }

    #[test]
    fn bit_vectors_msb_first() {
        let v = Cursor::new(&[0b1010_0000, 0b1000_0000])
            .bit_vector(9)
            .unwrap();
        assert_eq!(
            v,
            vec![true, false, true, false, false, false, false, false, true]
        );
    }

    #[test]
    fn start_header_crc_checked() {
        let mut h = [0u8; 32];
        h[..6].copy_from_slice(&SIGNATURE);
        h[7] = 4;
        h[12] = 5; // next offset
        h[20] = 7; // next size
        let crc = crate::crc32::crc32(&h[12..32]);
        h[8..12].copy_from_slice(&crc.to_le_bytes());
        let s = parse_start_header(&h).unwrap();
        assert_eq!((s.next_offset, s.next_size), (5, 7));
        h[13] ^= 1;
        assert!(parse_start_header(&h).is_none());
    }

    #[test]
    fn names_are_bounded() {
        let limits = Limits {
            max_name_len: 3,
            ..Limits::default()
        };
        let data: Vec<u8> = "abcd\0"
            .encode_utf16()
            .flat_map(|u| u.to_le_bytes())
            .collect();
        assert!(matches!(
            utf16_names(&data, 1, &limits),
            Err(Error::Limit(_))
        ));
        let data: Vec<u8> = "ab\0c\0"
            .encode_utf16()
            .flat_map(|u| u.to_le_bytes())
            .collect();
        assert_eq!(utf16_names(&data, 2, &limits).unwrap(), vec!["ab", "c"]);
        assert!(utf16_names(&data, 1, &limits).is_err());
    }
}

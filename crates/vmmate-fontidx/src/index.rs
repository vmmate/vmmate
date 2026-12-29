//! The font index file, `VMMFIDX1` (docs/specs/controller-font-index.md section 4.2): per data
//! and host font file the faces win32u adds, in order, and per face the metrics
//! `EnumFontFamiliesExW` reports when the font metrics helper knows them. All integers
//! little-endian.

use crate::le::{pad4, put32, rd32};

pub const MAGIC: &[u8; 8] = b"VMMFIDX1";
/// The format version in the header.
pub const VERSION: u32 = 1;
/// An index that would be larger is not written.
pub const MAX_INDEX: usize = 48 << 20;
/// The size of a metrics record (the field order of `NEWTEXTMETRICW`, section 4.2).
pub const METRICS_SIZE: usize = 80;
/// The metrics index of a face without metrics.
pub const NO_METRICS: u32 = u32::MAX;
/// Faces per record at most.
const MAX_FACES: u32 = 256;
const HEADER: usize = 64;

/// A face entry: type 1 (sfnt blob), 2 (FNT face) or 3 (FreeType face), the number of faces the
/// file declares, its metrics if known, and its payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub face_type: u32,
    pub declared: u32,
    pub metrics: Option<[u8; METRICS_SIZE]>,
    pub payload: Vec<u8>,
}

/// One font file: a bare name (data files) or the listed absolute path (host files); `None`:
/// in-process (kind 0).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    pub name: Vec<u8>,
    pub faces: Option<Vec<Entry>>,
}

/// The index; `None` when it would exceed [`MAX_INDEX`] or a record cannot be written.
pub fn build(data_dir: &[u8], data: &[Record], host: &[Record]) -> Option<Vec<u8>> {
    if data_dir.contains(&0) {
        return None;
    }
    let mut out = vec![0u8; HEADER];
    out.get_mut(..8)?.copy_from_slice(MAGIC);
    out.extend_from_slice(data_dir);
    out.push(0);
    pad4(&mut out);
    let mut metrics: Vec<u8> = Vec::new();
    let data_off = out.len();
    for r in data {
        record(&mut out, &mut metrics, r)?;
    }
    let host_off = out.len();
    for r in host {
        record(&mut out, &mut metrics, r)?;
    }
    let metrics_off = out.len();
    out.extend_from_slice(&metrics);
    if out.len() > MAX_INDEX {
        return None;
    }
    let words = [
        out.len(),
        VERSION as usize,
        HEADER,
        data.len(),
        data_off,
        host.len(),
        host_off,
        metrics.len() / METRICS_SIZE,
        metrics_off,
        METRICS_SIZE,
    ];
    for (i, w) in words.into_iter().enumerate() {
        let w = u32::try_from(w).ok()?;
        out.get_mut(8 + 4 * i..12 + 4 * i)?
            .copy_from_slice(&w.to_le_bytes());
    }
    Some(out)
}

fn record(out: &mut Vec<u8>, metrics: &mut Vec<u8>, r: &Record) -> Option<()> {
    if r.name.is_empty() || r.name.contains(&0) {
        return None;
    }
    let start = out.len();
    let faces: &[Entry] = r.faces.as_deref().unwrap_or(&[]);
    if faces.len() > MAX_FACES as usize {
        return None;
    }
    put32(out, 0);
    put32(out, u32::from(r.faces.is_some()));
    put32(out, u32::try_from(faces.len()).ok()?);
    put32(out, u32::try_from(r.name.len()).ok()?);
    out.extend_from_slice(&r.name);
    out.push(0);
    pad4(out);
    for e in faces {
        if !(1..=3).contains(&e.face_type) {
            return None;
        }
        let entry = out.len();
        put32(out, 0);
        put32(out, e.face_type);
        put32(out, e.declared);
        match &e.metrics {
            Some(m) => {
                put32(out, u32::try_from(metrics.len() / METRICS_SIZE).ok()?);
                metrics.extend_from_slice(m);
            }
            None => put32(out, NO_METRICS),
        }
        put32(out, u32::try_from(e.payload.len()).ok()?);
        out.extend_from_slice(&e.payload);
        pad4(out);
        let len = u32::try_from(out.len() - entry).ok()?;
        out.get_mut(entry..entry + 4)?
            .copy_from_slice(&len.to_le_bytes());
        if out.len() + metrics.len() > MAX_INDEX {
            return None;
        }
    }
    let len = u32::try_from(out.len() - start).ok()?;
    out.get_mut(start..start + 4)?
        .copy_from_slice(&len.to_le_bytes());
    (out.len() + metrics.len() <= MAX_INDEX).then_some(())
}

/// The reader check of section 4.2, which `current` applies before reusing a file.
pub fn valid(b: &[u8]) -> bool {
    check(b).is_some()
}

fn check(b: &[u8]) -> Option<()> {
    if b.len() < HEADER || b.len() > MAX_INDEX || b.get(..8)? != MAGIC {
        return None;
    }
    let w = |i: usize| rd32(b, 8 + 4 * i).map(|v| v as usize);
    let (total, version, path_off) = (w(0)?, w(1)?, w(2)?);
    let (data_n, data_off, host_n, host_off) = (w(3)?, w(4)?, w(5)?, w(6)?);
    let (metrics_n, metrics_off, metrics_size) = (w(7)?, w(8)?, w(9)?);
    if total != b.len()
        || version != VERSION as usize
        || metrics_size != METRICS_SIZE
        || b.get(48..HEADER)?.iter().any(|&x| x != 0)
        || path_off < HEADER
        || path_off >= data_off
        || !b.get(path_off..data_off)?.contains(&0)
        || metrics_off > b.len()
        || metrics_n.checked_mul(METRICS_SIZE)? != b.len() - metrics_off
    {
        return None;
    }
    if records(b, data_off, data_n, metrics_n)? != host_off
        || records(b, host_off, host_n, metrics_n)? != metrics_off
    {
        return None;
    }
    Some(())
}

/// Check `n` records from `at`; where they end.
fn records(b: &[u8], mut at: usize, n: usize, metrics_n: usize) -> Option<usize> {
    for _ in 0..n {
        let len = rd32(b, at)? as usize;
        let end = at.checked_add(len)?;
        if !len.is_multiple_of(4) || len < 16 || end > b.len() {
            return None;
        }
        let rec = b.get(at..end)?;
        let kind = rd32(rec, 4)?;
        let faces = rd32(rec, 8)?;
        let nlen = rd32(rec, 12)? as usize;
        if kind > 1 || (kind == 0 && faces != 0) || faces > MAX_FACES || nlen == 0 {
            return None;
        }
        let name = rec.get(16..16usize.checked_add(nlen)?)?;
        if name.contains(&0) || *rec.get(16 + nlen)? != 0 {
            return None;
        }
        let mut e = (16 + nlen + 1).next_multiple_of(4);
        for _ in 0..faces {
            let elen = rd32(rec, e)? as usize;
            let face_type = rd32(rec, e + 4)?;
            let declared = rd32(rec, e + 8)?;
            let mi = rd32(rec, e + 12)?;
            let plen = rd32(rec, e + 16)? as usize;
            let eend = e.checked_add(elen)?;
            if !elen.is_multiple_of(4)
                || elen < 20
                || eend > rec.len()
                || !(1..=3).contains(&face_type)
                || declared == 0
                || declared > MAX_FACES
                || (mi != NO_METRICS && mi as usize >= metrics_n)
                || plen == 0
                || 20usize.checked_add(plen)?.next_multiple_of(4) != elen
            {
                return None;
            }
            e = eend;
        }
        if e != rec.len() {
            return None;
        }
        at = end;
    }
    Some(at)
}

/// One record of a valid index as it lies in the file: its section, name, kind and byte range.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Placed {
    /// A host file record (else a data file record).
    pub host: bool,
    pub name: Vec<u8>,
    pub kind: u32,
    pub range: std::ops::Range<usize>,
}

/// An index that passes [`valid`]: its data font directory and its records in file order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Layout {
    pub data_dir: Vec<u8>,
    pub records: Vec<Placed>,
}

/// The records of `b`; `None` when it fails the reader check.
pub fn layout(b: &[u8]) -> Option<Layout> {
    check(b)?;
    let w = |i: usize| rd32(b, 8 + 4 * i).map(|v| v as usize);
    let (path_off, data_n, data_off, host_n) = (w(2)?, w(3)?, w(4)?, w(5)?);
    let dir = b.get(path_off..data_off)?;
    let data_dir = dir.get(..dir.iter().position(|&x| x == 0)?)?.to_vec();
    let mut records = Vec::with_capacity(data_n.checked_add(host_n)?);
    let mut at = data_off;
    for i in 0..data_n.checked_add(host_n)? {
        let len = rd32(b, at)? as usize;
        let nlen = rd32(b, at + 12)? as usize;
        records.push(Placed {
            host: i >= data_n,
            name: b.get(at + 16..at + 16 + nlen)?.to_vec(),
            kind: rd32(b, at + 4)?,
            range: at..at + len,
        });
        at += len;
    }
    Some(Layout { data_dir, records })
}

/// Why [`splice`] made no index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpliceError {
    /// The unit's index fails the reader check of section 4.2.
    Base,
    /// The other index fails it.
    Other,
    /// The result would fail it or exceed [`MAX_INDEX`].
    Result,
}

/// The index `base` with the record of each name in `names` taken from `other` (the record of
/// the same name in the same section). Each taken record is copied byte for byte except each
/// face entry's metrics index, which section 4.2 item 4 makes point into this file's metrics
/// array: the 80-byte metrics record it pointed at in `other` is copied there, in face order.
/// Every other record and the data font directory stay `base`'s. Also returns the names that
/// `base` or `other` does not have (left as in `base`).
pub fn splice(
    base: &[u8],
    other: &[u8],
    names: &[Vec<u8>],
) -> Result<(Vec<u8>, Vec<Vec<u8>>), SpliceError> {
    let lb = layout(base).ok_or(SpliceError::Base)?;
    let lo = layout(other).ok_or(SpliceError::Other)?;
    let metrics_of = |b: &[u8]| -> Option<usize> { rd32(b, 8 + 4 * 8).map(|v| v as usize) };
    let (mb, mo) = (
        metrics_of(base).ok_or(SpliceError::Base)?,
        metrics_of(other).ok_or(SpliceError::Other)?,
    );
    let mut missing: Vec<Vec<u8>> = names
        .iter()
        .filter(|n| !lb.records.iter().any(|r| &r.name == *n))
        .cloned()
        .collect();
    let path_end = lb.records.first().map_or(HEADER, |r| r.range.start);
    let mut out = base.get(..path_end).ok_or(SpliceError::Base)?.to_vec();
    let mut metrics: Vec<u8> = Vec::new();
    let mut host_off = None;
    let mut data_n = 0usize;
    for r in &lb.records {
        if r.host && host_off.is_none() {
            host_off = Some(out.len());
        }
        data_n += usize::from(!r.host);
        let want = names.contains(&r.name);
        let from = want
            .then(|| {
                lo.records
                    .iter()
                    .find(|o| o.host == r.host && o.name == r.name)
            })
            .flatten();
        if want && from.is_none() && !missing.contains(&r.name) {
            missing.push(r.name.clone());
        }
        let (src, range, src_metrics) = match from {
            Some(o) => (other, o.range.clone(), mo),
            None => (base, r.range.clone(), mb),
        };
        let rec = src.get(range).ok_or(SpliceError::Result)?;
        let start = out.len();
        out.extend_from_slice(rec);
        // renumber the metrics indexes into this file's array, copying the records they name
        let faces = rd32(rec, 8).ok_or(SpliceError::Result)?;
        let nlen = rd32(rec, 12).ok_or(SpliceError::Result)? as usize;
        let mut e = (16 + nlen + 1).next_multiple_of(4);
        for _ in 0..faces {
            let elen = rd32(rec, e).ok_or(SpliceError::Result)? as usize;
            let mi = rd32(rec, e + 12).ok_or(SpliceError::Result)?;
            if mi != NO_METRICS {
                let at = (mi as usize)
                    .checked_mul(METRICS_SIZE)
                    .and_then(|o| o.checked_add(src_metrics))
                    .ok_or(SpliceError::Result)?;
                let m = at
                    .checked_add(METRICS_SIZE)
                    .and_then(|end| src.get(at..end))
                    .ok_or(SpliceError::Result)?;
                let new =
                    u32::try_from(metrics.len() / METRICS_SIZE).map_err(|_| SpliceError::Result)?;
                metrics.extend_from_slice(m);
                out.get_mut(start + e + 12..start + e + 16)
                    .ok_or(SpliceError::Result)?
                    .copy_from_slice(&new.to_le_bytes());
            }
            e += elen;
        }
    }
    let host_off = host_off.unwrap_or(out.len());
    let metrics_off = out.len();
    out.extend_from_slice(&metrics);
    let words = [
        out.len(),
        VERSION as usize,
        HEADER,
        data_n,
        path_end,
        lb.records.len() - data_n,
        host_off,
        metrics.len() / METRICS_SIZE,
        metrics_off,
        METRICS_SIZE,
    ];
    for (i, w) in words.into_iter().enumerate() {
        let w = u32::try_from(w).map_err(|_| SpliceError::Result)?;
        out.get_mut(8 + 4 * i..12 + 4 * i)
            .ok_or(SpliceError::Result)?
            .copy_from_slice(&w.to_le_bytes());
    }
    if !valid(&out) {
        return Err(SpliceError::Result);
    }
    Ok((out, missing))
}

// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-wic/LICENSE)
//! HEIF (HEIC) still images (docs/designs/wic-rust.md §7): our own bounded walk of
//! the ISOBMFF boxes (`ftyp`, `meta`: `pitm`, `iinf`, `iref`, `iprp`) finds the primary image, its
//! size, transform, alpha plane and ICC profile; the pixels come from a hardware decoder the COM
//! layer installs (macOS: ImageIO / VideoToolbox HEVC through the media gate, `com/hw.rs`). There
//! is no software HEVC decoder here: without the hook a HEIF file does not decode (as on a Windows
//! without the HEIF extension).
//!
//! The primary item must be `hvc1` or a `grid` of `hvc1` tiles; unknown essential properties are
//! refused (AVIF, JPEG-in-HEIF, HEIF sequences without an item: other decoders'). A `clap` crop
//! (odd sizes) is ImageIO's to apply; the frame is the crop.
//! `irot`/`imir` are applied in `ipma` order (the HEIF spec, and Windows' decoder, report the
//! displayed size), so the frame is the picture as shown; the hook decodes the stored one.
//! Native format 32bppBGRA when the file has an alpha plane, else 32bppBGR (alpha byte 255).

use super::{Decoder, Error, Info, be32};
use crate::fmt::Fmt;

/// A HEIF decoder the COM layer installs: the primary image, `width` x `height` as stored (no
/// transform), into `out` (rows of `stride`) as 32-bit B, G, R, A (straight alpha; 255 for an
/// opaque file); false: not decoded (no hardware path, ImageIO disagreed or failed).
pub type Hw = fn(bytes: &[u8], width: u32, height: u32, out: &mut [u8], stride: usize) -> bool;

static HW: std::sync::OnceLock<Hw> = std::sync::OnceLock::new();

/// Installs the decoder (once per process; later calls are ignored).
pub fn set_hw(f: Hw) {
    let _ = HW.set(f);
}

static READY: std::sync::OnceLock<fn() -> bool> = std::sync::OnceLock::new();

/// Installs the check that the installed decoder can decode now (the COM layer: the engine's
/// media library answers IMAGE_CAPS with its HEIF bit; an older one does not). Called only once a
/// file looks like HEIF or the HEIF class is asked for, so it may load things. Once per process.
pub fn set_ready(f: fn() -> bool) {
    let _ = READY.set(f);
}

/// Whether a HEIF decoder is installed and ready (else HEIF files are not ours: Wine's answers,
/// as on a Windows without the HEIF extension).
#[must_use]
pub fn has_hw() -> bool {
    HW.get().is_some() && READY.get().is_none_or(|r| r())
}

/// Brands of HEVC-coded HEIF (ISO/IEC 23008-12 Annex B); `mif1`/`msf1` alone also name AVIF and
/// others, so they only count with an HEVC primary item, which the parse checks anyway.
const BRANDS: [&[u8; 4]; 10] = [
    b"heic", b"heix", b"heim", b"heis", b"hevc", b"hevx", b"hevm", b"hevs", b"mif1", b"msf1",
];

/// Whether `b` starts like a HEIF file (`ftyp` box whose major brand is one of [`BRANDS`]): the
/// factory's sniff, and the pattern registered for the class (`ftyp` + brand at offset 4).
#[must_use]
pub fn sniff(b: &[u8]) -> bool {
    b.len() >= 12 && &b[4..8] == b"ftyp" && BRANDS.iter().any(|x| &b[8..12] == *x)
}

/// Most items, properties, tiles or transforms looked at (iPhone files: ~50 items; a 100 MP grid
/// ~400 tiles); more is refused.
const MAX_ITEMS: usize = 4096;
/// Largest side (as JPEG): larger files are refused.
const MAX_SIDE: u32 = 65535;

/// One transformative property, in the order applied.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Op {
    /// `irot`: anti-clockwise by this many quarter turns (1..3)
    Rot(u8),
    /// `imir`: axis 0 = vertical (left and right swap), 1 = horizontal (top and bottom swap)
    Mirror(u8),
}

/// Boxes inside `b`: (type, body) each, until the bytes end or a size is invalid (then the rest
/// is skipped and `bad` set).
struct Boxes<'a> {
    b: &'a [u8],
    at: usize,
    bad: bool,
}

fn boxes(b: &[u8]) -> Boxes<'_> {
    Boxes {
        b,
        at: 0,
        bad: false,
    }
}

impl<'a> Iterator for Boxes<'a> {
    type Item = ([u8; 4], &'a [u8]);

    fn next(&mut self) -> Option<Self::Item> {
        let rest = self.b.get(self.at..)?;
        if rest.is_empty() {
            return None;
        }
        let fail = |s: &mut Self| {
            s.bad = true;
            s.at = s.b.len();
            None
        };
        if rest.len() < 8 {
            return fail(self);
        }
        let size = be32(rest, 0)? as u64;
        let ty: [u8; 4] = rest[4..8].try_into().ok()?;
        let (head, size) = match size {
            0 => (8u64, rest.len() as u64),
            1 => {
                let Some(s) = rest.get(8..16) else {
                    return fail(self);
                };
                (16, u64::from_be_bytes(s.try_into().ok()?))
            }
            s => (8, s),
        };
        if size < head || size > rest.len() as u64 {
            return fail(self);
        }
        self.at += size as usize;
        Some((ty, &rest[head as usize..size as usize]))
    }
}

/// A full box's version and the body after version and flags.
fn full(body: &[u8]) -> Option<(u8, u32, &[u8])> {
    let vf = be32(body, 0)?;
    Some(((vf >> 24) as u8, vf & 0xff_ffff, body.get(4..)?))
}

fn be16(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_be_bytes(b.get(at..at + 2)?.try_into().ok()?))
}

/// An item id of `v0` width (16 bits) or 32 bits, at `at`; (id, next offset).
fn id_at(b: &[u8], at: usize, wide: bool) -> Option<(u32, usize)> {
    if wide {
        Some((be32(b, at)?, at + 4))
    } else {
        Some((u32::from(be16(b, at)?), at + 2))
    }
}

/// What the parse found.
#[derive(Clone, Debug, PartialEq)]
pub struct Parsed {
    /// the size of the primary image as ImageIO decodes it (`ispe`, or its `clap` crop)
    pub coded: (u32, u32),
    /// transforms, in the order applied
    pub ops: Vec<Op>,
    pub alpha: bool,
    /// the ICC profile's bytes in the file (`colr` of type `prof` or `rICC`)
    pub icc: Option<core::ops::Range<usize>>,
}

impl Parsed {
    /// The displayed size (after the transforms).
    #[must_use]
    pub fn size(&self) -> (u32, u32) {
        let quarter = self
            .ops
            .iter()
            .filter(|o| matches!(o, Op::Rot(1 | 3)))
            .count();
        if quarter % 2 == 1 {
            (self.coded.1, self.coded.0)
        } else {
            self.coded
        }
    }
}

/// `slot` takes `body` unless it already has a box: a second one is refused.
fn once<'a>(slot: &mut Option<&'a [u8]>, body: &'a [u8]) -> Result<(), Error> {
    if slot.replace(body).is_some() {
        return Err(Error::Corrupt);
    }
    Ok(())
}

/// The boxes of `file` that describe its primary image (nothing is decoded).
pub fn parse(file: &[u8]) -> Result<Parsed, Error> {
    if !sniff(file) {
        return Err(Error::Unsupported);
    }
    let mut top = boxes(file);
    let (ty, ftyp) = top.next().ok_or(Error::Corrupt)?;
    if &ty != b"ftyp" || ftyp.len() < 8 {
        return Err(Error::Corrupt);
    }
    // one `meta`, and in it at most one of each box we read: with two, ImageIO may pick another
    // primary image than ours, and our size, transform and alpha would be applied to its picture;
    // the spec allows one of each
    let mut meta = None;
    for (ty, body) in top.by_ref() {
        if &ty == b"meta" {
            once(&mut meta, body)?;
        }
    }
    let meta = meta.ok_or(Error::Corrupt)?;
    let (_, _, meta) = full(meta).ok_or(Error::Corrupt)?;
    let (mut hdlr, mut pitm, mut iinf, mut iref, mut iprp) = (None, None, None, None, None);
    let (mut iloc, mut idat) = (None, None);
    let mut kids = boxes(meta);
    for (ty, body) in kids.by_ref() {
        match &ty {
            b"hdlr" => once(&mut hdlr, body)?,
            b"pitm" => once(&mut pitm, body)?,
            b"iinf" => once(&mut iinf, body)?,
            b"iref" => once(&mut iref, body)?,
            b"iprp" => once(&mut iprp, body)?,
            b"iloc" => once(&mut iloc, body)?,
            b"idat" => once(&mut idat, body)?,
            _ => {}
        }
    }
    if kids.bad {
        return Err(Error::Corrupt);
    }
    // the handler must be 'pict' (a still image)
    let hdlr = full(hdlr.ok_or(Error::Corrupt)?).ok_or(Error::Corrupt)?.2;
    if hdlr.get(4..8) != Some(b"pict") {
        return Err(Error::Unsupported);
    }
    let (v, _, p) = full(pitm.ok_or(Error::Corrupt)?).ok_or(Error::Corrupt)?;
    let primary = id_at(p, 0, v != 0).ok_or(Error::Corrupt)?.0;

    let items = item_types(iinf.ok_or(Error::Corrupt)?)?;
    let type_of = |id: u32| {
        items
            .binary_search_by_key(&id, |&(i, _)| i)
            .ok()
            .map(|k| items[k].1)
    };
    let refs = iref
        .map(full)
        .map(|r| r.ok_or(Error::Corrupt))
        .transpose()?;
    // the items whose data the decode reads: their extents must lie in the file (a truncated
    // file's HEVC data would decode as garbage, not fail)
    let mut need: Vec<u32> = vec![primary];
    match &type_of(primary).ok_or(Error::Corrupt)? {
        b"hvc1" => {}
        b"grid" => {
            // every tile an HEVC item
            let mut tiles = 0usize;
            let (v, _, r) = refs.ok_or(Error::Corrupt)?;
            for_refs(r, v != 0, |kind, from, to| {
                if kind == *b"dimg" && from == primary {
                    tiles += 1;
                    if tiles > MAX_ITEMS || type_of(to) != Some(*b"hvc1") {
                        return Err(Error::Unsupported);
                    }
                    need.push(to);
                }
                Ok(())
            })?;
            if tiles == 0 {
                return Err(Error::Corrupt);
            }
        }
        _ => return Err(Error::Unsupported),
    }
    // items whose `auxl` reference names the primary image: candidates for its alpha plane
    let mut aux: Vec<u32> = Vec::new();
    if let Some((v, _, r)) = refs {
        for_refs(r, v != 0, |kind, from, to| {
            if kind == *b"auxl" && to == primary && aux.len() < 16 {
                aux.push(from);
            }
            Ok(())
        })?;
    }

    let iprp = iprp.ok_or(Error::Corrupt)?;
    let (mut ipco, mut ipma) = (None, None);
    for (ty, body) in boxes(iprp) {
        match &ty {
            b"ipco" => once(&mut ipco, body)?,
            b"ipma" => once(&mut ipma, body)?,
            _ => {}
        }
    }
    let ipco = ipco.ok_or(Error::Corrupt)?;
    // the properties, 1-based in ipma: (type, body) by index
    let mut props: Vec<([u8; 4], &[u8])> = Vec::new();
    let mut pb = boxes(ipco);
    for p in pb.by_ref() {
        if props.len() >= MAX_ITEMS {
            return Err(Error::Unsupported);
        }
        props.push(p);
    }
    if pb.bad {
        return Err(Error::Corrupt);
    }
    let base = file.as_ptr() as usize;
    let mut out = Parsed {
        coded: (0, 0),
        ops: Vec::new(),
        alpha: false,
        icc: None,
    };
    let mut ispe = None;
    let mut clap: Option<(u32, u32)> = None;
    let mut alpha = false;
    for_assoc(ipma.ok_or(Error::Corrupt)?, |item, essential, index| {
        if index == 0 {
            return Ok(());
        }
        let &(ty, body) = props.get(index as usize - 1).ok_or(Error::Corrupt)?;
        if item == primary {
            match &ty {
                b"ispe" => {
                    let (_, _, b) = full(body).ok_or(Error::Corrupt)?;
                    ispe = Some((
                        be32(b, 0).ok_or(Error::Corrupt)?,
                        be32(b, 4).ok_or(Error::Corrupt)?,
                    ));
                }
                b"irot" | b"imir" => {
                    let v = *body.first().ok_or(Error::Corrupt)?;
                    if out.ops.len() >= 8 {
                        return Err(Error::Unsupported);
                    }
                    let op = if &ty == b"irot" {
                        Op::Rot(v & 3)
                    } else {
                        Op::Mirror(v & 1)
                    };
                    if op != Op::Rot(0) {
                        out.ops.push(op);
                    }
                }
                b"colr" => {
                    let kind = body.get(..4).ok_or(Error::Corrupt)?;
                    if (kind == b"prof" || kind == b"rICC") && body.len() > 4 && out.icc.is_none() {
                        let at = body.as_ptr() as usize - base + 4;
                        out.icc = Some(at..at + body.len() - 4);
                    }
                }
                // a crop (odd sizes: HEVC codes whole 2x2 blocks, `clap` cuts the extra row or
                // column off): ImageIO applies it, so its picture is the crop; only before any
                // rotation or mirror (the spec's order), with integer sizes
                b"clap" => {
                    if !out.ops.is_empty() || clap.is_some() {
                        return Err(Error::Unsupported);
                    }
                    let f = |i: usize| be32(body, i * 4).ok_or(Error::Corrupt);
                    let (wn, wd, hn, hd) = (f(0)?, f(1)?, f(2)?, f(3)?);
                    if wd == 0 || hd == 0 || wn % wd != 0 || hn % hd != 0 {
                        return Err(Error::Unsupported);
                    }
                    clap = Some((wn / wd, hn / hd));
                }
                b"hvcC" | b"pixi" | b"pasp" | b"clli" | b"mdcv" | b"cclv" | b"amve" | b"rloc"
                | b"lsel" | b"auxC" => {}
                _ if essential => return Err(Error::Unsupported),
                _ => {}
            }
        } else if aux.contains(&item) && &ty == b"auxC" {
            let (_, _, urn) = full(body).ok_or(Error::Corrupt)?;
            let urn = urn.split(|&c| c == 0).next().unwrap_or_default();
            if (urn == b"urn:mpeg:hevc:2015:auxid:1"
                || urn == b"urn:mpeg:mpegB:cicp:systems:auxiliary:alpha")
                && !alpha
            {
                alpha = true;
                need.push(item);
            }
        }
        Ok(())
    })?;
    let (iw, ih) = ispe.ok_or(Error::Corrupt)?;
    let (w, h) = clap.unwrap_or((iw, ih));
    if w == 0 || h == 0 || w > iw || h > ih {
        return Err(Error::Corrupt);
    }
    if w > MAX_SIDE || h > MAX_SIDE {
        return Err(Error::TooBig);
    }
    out.coded = (w, h);
    out.alpha = alpha;
    need.sort_unstable();
    need.dedup();
    check_extents(
        iloc.ok_or(Error::Corrupt)?,
        file.len(),
        idat.map_or(0, <[u8]>::len),
        &need,
    )?;
    Ok(out)
}

/// Every item of `need` (sorted) is in `iloc` with every extent inside the file (construction
/// method 0) or the `idat` box (method 1); other methods (item references) are refused.
fn check_extents(iloc: &[u8], file_len: usize, idat_len: usize, need: &[u32]) -> Result<(), Error> {
    let (v, _, b) = full(iloc).ok_or(Error::Corrupt)?;
    if v > 2 {
        return Err(Error::Unsupported);
    }
    let sizes = be16(b, 0).ok_or(Error::Corrupt)?;
    let (off_sz, len_sz, base_sz) = (sizes >> 12, (sizes >> 8) & 15, (sizes >> 4) & 15);
    let idx_sz = if v >= 1 { sizes & 15 } else { 0 };
    let field = |b: &[u8], at: usize, n: u16| -> Option<(u64, usize)> {
        match n {
            0 => Some((0, at)),
            4 => Some((u64::from(be32(b, at)?), at + 4)),
            8 => Some((
                u64::from_be_bytes(b.get(at..at + 8)?.try_into().ok()?),
                at + 8,
            )),
            _ => None,
        }
    };
    let (count, mut at) = if v < 2 {
        (u32::from(be16(b, 2).ok_or(Error::Corrupt)?), 4)
    } else {
        (be32(b, 2).ok_or(Error::Corrupt)?, 6)
    };
    // per item of `need`: whether its entry was seen (an item id twice in `iloc` is refused: the
    // spec has one entry per item, and a second could point the decode at other data than the one
    // checked here; counting entries let a duplicate stand in for a missing item, wic-heif2)
    let mut seen = vec![false; need.len()];
    for _ in 0..count {
        let (id, next) = id_at(b, at, v == 2).ok_or(Error::Corrupt)?;
        at = next;
        let method = if v >= 1 {
            let m = be16(b, at).ok_or(Error::Corrupt)? & 15;
            at += 2;
            m
        } else {
            0
        };
        at += 2; // data_reference_index
        let (base, next) = field(b, at, base_sz).ok_or(Error::Corrupt)?;
        at = next;
        let extents = be16(b, at).ok_or(Error::Corrupt)?;
        at += 2;
        let wanted = need.binary_search(&id).ok();
        if let Some(k) = wanted {
            if core::mem::replace(&mut seen[k], true) {
                return Err(Error::Corrupt);
            }
            if method > 1 || extents == 0 {
                return Err(Error::Unsupported);
            }
        }
        let limit = if method == 1 { idat_len } else { file_len } as u64;
        // extents of zero-sized fields take no bytes and are all the same: one is enough (else
        // 65535 extents x thousands of items would spin without reading anything)
        let per_extent = off_sz + len_sz + idx_sz;
        let extents = if per_extent == 0 {
            extents.min(1)
        } else {
            extents
        };
        for _ in 0..extents {
            let (_, next) = field(b, at, idx_sz).ok_or(Error::Corrupt)?;
            let (off, next) = field(b, next, off_sz).ok_or(Error::Corrupt)?;
            let (len, next) = field(b, next, len_sz).ok_or(Error::Corrupt)?;
            at = next;
            // length 0: to the end of the file / idat
            let end = base
                .checked_add(off)
                .and_then(|s| s.checked_add(len))
                .ok_or(Error::Corrupt)?;
            if wanted.is_some() && (end > limit || base.saturating_add(off) >= limit) {
                return Err(Error::Corrupt);
            }
        }
    }
    if !seen.iter().all(|&x| x) {
        return Err(Error::Corrupt);
    }
    Ok(())
}

/// (item id, item type) of every `infe` (version 2 or 3), sorted by id; duplicates refused.
fn item_types(iinf: &[u8]) -> Result<Vec<(u32, [u8; 4])>, Error> {
    let (v, _, b) = full(iinf).ok_or(Error::Corrupt)?;
    let skip = if v == 0 { 2 } else { 4 };
    let mut out = Vec::new();
    let mut it = boxes(b.get(skip..).ok_or(Error::Corrupt)?);
    for (ty, body) in it.by_ref() {
        if &ty != b"infe" {
            continue;
        }
        let (v, _, e) = full(body).ok_or(Error::Corrupt)?;
        if v < 2 {
            continue; // version 0/1: no item type (not an image item)
        }
        let (id, at) = id_at(e, 0, v >= 3).ok_or(Error::Corrupt)?;
        let ty: [u8; 4] = e
            .get(at + 2..at + 6)
            .ok_or(Error::Corrupt)?
            .try_into()
            .map_err(|_| Error::Corrupt)?;
        if out.len() >= MAX_ITEMS {
            return Err(Error::Unsupported);
        }
        out.push((id, ty));
    }
    if it.bad {
        return Err(Error::Corrupt);
    }
    out.sort_unstable_by_key(|&(i, _)| i);
    if out.windows(2).any(|w| w[0].0 == w[1].0) {
        return Err(Error::Corrupt);
    }
    Ok(out)
}

/// Every reference of an `iref` body (after version/flags): f(kind, from, to).
fn for_refs(
    b: &[u8],
    wide: bool,
    mut f: impl FnMut([u8; 4], u32, u32) -> Result<(), Error>,
) -> Result<(), Error> {
    let mut it = boxes(b);
    for (kind, body) in it.by_ref() {
        let (from, at) = id_at(body, 0, wide).ok_or(Error::Corrupt)?;
        let n = be16(body, at).ok_or(Error::Corrupt)? as usize;
        let mut at = at + 2;
        for _ in 0..n {
            let (to, next) = id_at(body, at, wide).ok_or(Error::Corrupt)?;
            at = next;
            f(kind, from, to)?;
        }
    }
    if it.bad {
        return Err(Error::Corrupt);
    }
    Ok(())
}

/// Every association of an `ipma` box: f(item, essential, property index (1-based, 0: none)).
fn for_assoc(
    ipma: &[u8],
    mut f: impl FnMut(u32, bool, u16) -> Result<(), Error>,
) -> Result<(), Error> {
    let (v, flags, b) = full(ipma).ok_or(Error::Corrupt)?;
    let n = be32(b, 0).ok_or(Error::Corrupt)? as usize;
    let mut at = 4;
    for _ in 0..n {
        let (item, next) = id_at(b, at, v >= 1).ok_or(Error::Corrupt)?;
        let k = *b.get(next).ok_or(Error::Corrupt)?;
        at = next + 1;
        for _ in 0..k {
            let (essential, index) = if flags & 1 != 0 {
                let x = be16(b, at).ok_or(Error::Corrupt)?;
                at += 2;
                (x & 0x8000 != 0, x & 0x7fff)
            } else {
                let x = *b.get(at).ok_or(Error::Corrupt)?;
                at += 1;
                (x & 0x80 != 0, u16::from(x & 0x7f))
            };
            f(item, essential, index)?;
        }
    }
    Ok(())
}

/// Where a displayed pixel comes from: src = (ax x + bx y + cx, ay x + by y + cy).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Map {
    ax: i64,
    bx: i64,
    cx: i64,
    ay: i64,
    by: i64,
    cy: i64,
}

/// The one mapping from displayed to stored coordinates for `ops` applied to a `w` x `h` image.
fn compose(w: u32, h: u32, ops: &[Op]) -> Map {
    // sizes after each op
    let mut dims = vec![(i64::from(w), i64::from(h))];
    for op in ops {
        let (a, b) = *dims.last().unwrap_or(&(0, 0));
        dims.push(if matches!(op, Op::Rot(1 | 3)) {
            (b, a)
        } else {
            (a, b)
        });
    }
    let mut m = Map {
        ax: 1,
        bx: 0,
        cx: 0,
        ay: 0,
        by: 1,
        cy: 0,
    };
    for (k, op) in ops.iter().enumerate().rev() {
        let (wo, ho) = dims[k + 1];
        // this op's input coordinates from its output's (xo, yo) = (m.x, m.y):
        // xi = p xo + q yo + r, yi = s xo + t yo + u
        let (p, q, r, s, t, u) = match op {
            Op::Rot(1) => (0, -1, ho - 1, 1, 0, 0),
            Op::Rot(2) => (-1, 0, wo - 1, 0, -1, ho - 1),
            Op::Rot(3) => (0, 1, 0, -1, 0, wo - 1),
            Op::Mirror(0) => (-1, 0, wo - 1, 0, 1, 0),
            Op::Mirror(_) => (1, 0, 0, 0, -1, ho - 1),
            Op::Rot(_) => (1, 0, 0, 0, 1, 0),
        };
        m = Map {
            ax: p * m.ax + q * m.ay,
            bx: p * m.bx + q * m.by,
            cx: p * m.cx + q * m.cy + r,
            ay: s * m.ax + t * m.ay,
            by: s * m.bx + t * m.by,
            cy: s * m.cx + t * m.cy + u,
        };
    }
    m
}

/// `src` (`w` x `h` 32-bit pixels, rows of `w * 4`) with `ops` applied into `dst` (rows of
/// `stride`, the displayed size), in 64 x 64 tiles (rotations read columns).
pub fn orient(
    src: &[u8],
    w: u32,
    h: u32,
    ops: &[Op],
    dst: &mut [u8],
    stride: usize,
) -> Result<(), Error> {
    let m = compose(w, h, ops);
    let (dw, dh) = Parsed {
        coded: (w, h),
        ops: ops.to_vec(),
        alpha: false,
        icc: None,
    }
    .size();
    let (w, h, dw, dh) = (w as usize, h as usize, dw as usize, dh as usize);
    if dw == 0
        || dh == 0
        || src.len() < w * h * 4
        || stride < dw * 4
        || dst.len() < stride * (dh - 1) + dw * 4
    {
        return Err(Error::Corrupt);
    }
    const T: usize = 64;
    for ty in (0..dh).step_by(T) {
        for tx in (0..dw).step_by(T) {
            for y in ty..(ty + T).min(dh) {
                let row = &mut dst[y * stride..y * stride + dw * 4];
                for x in tx..(tx + T).min(dw) {
                    let (xi, yi) = (x as i64, y as i64);
                    let sx = (m.ax * xi + m.bx * yi + m.cx) as usize;
                    let sy = (m.ay * xi + m.by * yi + m.cy) as usize;
                    // always inside the picture (compose maps onto it); checked, never a panic
                    let s = (sx < w && sy < h).then(|| (sy * w + sx) * 4);
                    let p = s.and_then(|s| src.get(s..s + 4)).ok_or(Error::Corrupt)?;
                    row[x * 4..x * 4 + 4].copy_from_slice(p);
                }
            }
        }
    }
    Ok(())
}

pub struct Heif<'a> {
    bytes: &'a [u8],
    info: Info,
    parsed: Parsed,
}

impl<'a> Heif<'a> {
    pub fn new(bytes: &'a [u8]) -> Result<Self, Error> {
        let parsed = parse(bytes)?;
        let (width, height) = parsed.size();
        let info = Info {
            width,
            height,
            fmt: if parsed.alpha {
                Fmt::Bgra32
            } else {
                Fmt::Bgr32
            },
            dpi: (96.0, 96.0),
            palette: None,
            color_contexts: u32::from(parsed.icc.is_some()),
        };
        let (_, size) = info.layout()?;
        // a transformed picture decodes into a scratch frame first: both must fit the cap
        if !parsed.ops.is_empty() && size.saturating_mul(2) > crate::fmt::MAX_FRAME_BYTES {
            return Err(Error::TooBig);
        }
        Ok(Heif {
            bytes,
            info,
            parsed,
        })
    }

    /// The ICC profile's bytes, if the file has one.
    #[must_use]
    pub fn icc(&self) -> Option<&'a [u8]> {
        self.bytes.get(self.parsed.icc.clone()?)
    }

    #[must_use]
    pub fn parsed(&self) -> &Parsed {
        &self.parsed
    }
}

impl Decoder for Heif<'_> {
    fn info(&self) -> &Info {
        &self.info
    }

    fn decode_into(&self, out: &mut [u8]) -> Result<(), Error> {
        let (stride, size) = self.info.layout()?;
        if out.len() < size {
            return Err(Error::Corrupt);
        }
        let hw = HW.get().ok_or(Error::Unsupported)?;
        let (cw, ch) = self.parsed.coded;
        if self.parsed.ops.is_empty() {
            return if hw(self.bytes, cw, ch, &mut out[..size], stride) {
                Ok(())
            } else {
                Err(Error::Corrupt)
            };
        }
        let n = cw as usize * ch as usize * 4;
        let mut scratch = Vec::new();
        scratch.try_reserve_exact(n).map_err(|_| Error::TooBig)?;
        scratch.resize(n, 0);
        if !hw(self.bytes, cw, ch, &mut scratch, cw as usize * 4) {
            return Err(Error::Corrupt);
        }
        orient(&scratch, cw, ch, &self.parsed.ops, &mut out[..size], stride)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 3 x 2 pixels numbered 0..6 (first byte), transformed
    fn run(ops: &[Op]) -> (Vec<u8>, (u32, u32)) {
        let src: Vec<u8> = (0..6u8).flat_map(|i| [i, 0, 0, 0]).collect();
        let p = Parsed {
            coded: (3, 2),
            ops: ops.to_vec(),
            alpha: false,
            icc: None,
        };
        let (w, h) = p.size();
        let mut dst = vec![9u8; (w * h * 4) as usize];
        orient(&src, 3, 2, ops, &mut dst, w as usize * 4).unwrap();
        (dst.chunks(4).map(|c| c[0]).collect(), (w, h))
    }

    #[test]
    fn transforms() {
        // stored:  0 1 2
        //          3 4 5
        assert_eq!(run(&[]), (vec![0, 1, 2, 3, 4, 5], (3, 2)));
        // a quarter turn anti-clockwise: the right column on top
        assert_eq!(run(&[Op::Rot(1)]), (vec![2, 5, 1, 4, 0, 3], (2, 3)));
        assert_eq!(run(&[Op::Rot(2)]), (vec![5, 4, 3, 2, 1, 0], (3, 2)));
        // three quarter turns anti-clockwise = one clockwise (EXIF orientation 6)
        assert_eq!(run(&[Op::Rot(3)]), (vec![3, 0, 4, 1, 5, 2], (2, 3)));
        assert_eq!(run(&[Op::Mirror(0)]), (vec![2, 1, 0, 5, 4, 3], (3, 2)));
        assert_eq!(run(&[Op::Mirror(1)]), (vec![3, 4, 5, 0, 1, 2], (3, 2)));
        // in order: rotate, then mirror the rotated picture left-right (EXIF orientation 7)
        assert_eq!(
            run(&[Op::Rot(1), Op::Mirror(0)]),
            (vec![5, 2, 4, 1, 3, 0], (2, 3))
        );
        assert_eq!(
            run(&[Op::Mirror(0), Op::Rot(1)]),
            (vec![0, 3, 1, 4, 2, 5], (2, 3))
        );
    }
}

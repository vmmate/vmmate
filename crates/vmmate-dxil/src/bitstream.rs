//! The LLVM bitstream container format (as LLVM 3.7 writes it, and as DXC and Mesa's
//! NIR-to-DXIL write it): abbreviation IDs, blocks, BLOCKINFO, abbreviated and unabbreviated
//! records, fixed / VBR / char6 / array / blob operands.
//!
//! The reader produces a tree of [`Block`]s holding [`Record`]s and sub-blocks in stream order.
//!
//! Untrusted input rules:
//! - fixed fields up to 64 bits wide and VBR chunks up to 32 bits (Mesa's writer emits wide
//!   fixed fields; vkd3d rejected those, F-new-dxil1), VBR values are capped at 64 bits;
//! - nesting depth is capped, and so is the total number of operand values (a budget derived
//!   from the input size), since abbreviations with literal operands produce values that cost
//!   no bits;
//! - an array length or blob size is checked against the bits left before allocating.

use crate::Error;

/// Abbreviation IDs with a fixed meaning.
const END_BLOCK: u64 = 0;
const ENTER_SUBBLOCK: u64 = 1;
const DEFINE_ABBREV: u64 = 2;
const UNABBREV_RECORD: u64 = 3;

/// BLOCKINFO record codes.
const BLOCKINFO_CODE_SETBID: u32 = 1;

pub const BLOCKINFO_BLOCK_ID: u32 = 0;

const MAX_DEPTH: usize = 32;
/// A sane cap on one block's abbreviation list (each definition costs bits anyway).
const MAX_ABBREVS: usize = 1 << 16;

fn err(m: impl Into<String>) -> Error {
    Error::Bitstream(m.into())
}

/// A bit cursor over a little-endian 32-bit-word stream.
pub struct BitReader<'a> {
    data: &'a [u8],
    /// Position in bits.
    pos: usize,
    /// End in bits.
    end: usize,
}

impl<'a> BitReader<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        BitReader {
            data,
            pos: 0,
            end: data.len().saturating_mul(8),
        }
    }

    pub fn bit_pos(&self) -> usize {
        self.pos
    }

    pub fn bits_left(&self) -> usize {
        self.end.saturating_sub(self.pos)
    }

    pub fn at_end(&self) -> bool {
        self.pos >= self.end
    }

    /// Read `width` (0..=64) bits, least significant first.
    pub fn read(&mut self, width: u32) -> Result<u64, Error> {
        if width > 64 {
            return Err(err(format!("fixed width {width} > 64")));
        }
        let w = width as usize;
        if w > self.bits_left() {
            return Err(err("read past the end"));
        }
        let mut v = 0u64;
        let mut got = 0usize;
        // pos + w <= end (checked above), so these stay in range: shift < 8, take <= 8,
        // got < 64
        while got < w {
            let byte = *self
                .data
                .get(self.pos / 8)
                .ok_or_else(|| err("read past the end"))?;
            let shift = self.pos % 8;
            let take = 8usize.wrapping_sub(shift).min(w.wrapping_sub(got));
            let bits = (u64::from(byte) >> shift) & (1u64 << take).wrapping_sub(1);
            v |= bits << got;
            got = got.wrapping_add(take);
            self.pos = self.pos.wrapping_add(take);
        }
        Ok(v)
    }

    /// Read a VBR value with `width`-bit chunks (2..=32).
    pub fn read_vbr(&mut self, width: u32) -> Result<u64, Error> {
        if !(2..=32).contains(&width) {
            return Err(err(format!("VBR width {width}")));
        }
        let hi = 1u64 << width.wrapping_sub(1);
        let mut v = 0u64;
        let mut shift = 0u32;
        loop {
            let chunk = self.read(width)?;
            let payload = chunk & hi.wrapping_sub(1);
            if shift >= 64 || (shift > 0 && payload >> 64u32.wrapping_sub(shift) != 0) {
                if payload != 0 {
                    return Err(err("VBR value wider than 64 bits"));
                }
            } else {
                v |= payload << shift;
            }
            if chunk & hi == 0 {
                return Ok(v);
            }
            shift = shift.saturating_add(width.wrapping_sub(1));
            if shift > 64 + 32 {
                return Err(err("VBR value too long"));
            }
        }
    }

    /// Skip to the next 32-bit boundary.
    pub fn align32(&mut self) -> Result<(), Error> {
        let p = self.pos.div_ceil(32).saturating_mul(32);
        if p > self.end {
            return Err(err("align past the end"));
        }
        self.pos = p;
        Ok(())
    }

    fn skip_bytes(&mut self, n: usize) -> Result<(), Error> {
        let bits = n.checked_mul(8).ok_or_else(|| err("skip overflow"))?;
        if bits > self.bits_left() {
            return Err(err("skip past the end"));
        }
        self.pos = self.pos.saturating_add(bits);
        Ok(())
    }
}

/// One operand encoding of an abbreviation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AbbrevOp {
    Literal(u64),
    Fixed(u32),
    Vbr(u32),
    /// An array; its element encoding is the next (and last) operand.
    Array,
    Char6,
    Blob,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Abbrev {
    pub ops: Vec<AbbrevOp>,
}

/// A record: its code and operands (blob bytes separately).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    pub code: u32,
    pub ops: Vec<u64>,
    pub blob: Option<Vec<u8>>,
    /// The abbreviation ID it was read with (3 = unabbreviated).
    pub abbrev: u32,
}

/// One entry of a block, in stream order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Entry {
    Record(Record),
    Block(Block),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Block {
    pub id: u32,
    pub entries: Vec<Entry>,
    /// The abbreviation ID width of the block's entries.
    pub abbrev_width: u32,
    /// Bit range of the block's body in the stream (after its length word, through its
    /// END_BLOCK and alignment): for diagnostics and for tools that rewrite bitcode.
    pub body_bits: std::ops::Range<usize>,
}

impl Block {
    pub fn records(&self) -> impl Iterator<Item = &Record> {
        self.entries.iter().filter_map(|e| match e {
            Entry::Record(r) => Some(r),
            Entry::Block(_) => None,
        })
    }

    pub fn blocks(&self) -> impl Iterator<Item = &Block> {
        self.entries.iter().filter_map(|e| match e {
            Entry::Block(b) => Some(b),
            Entry::Record(_) => None,
        })
    }
}

/// Parser state shared by all blocks: BLOCKINFO abbreviations and the value budget.
struct Parser<'a> {
    r: BitReader<'a>,
    /// Abbreviations registered through BLOCKINFO, per block id.
    blockinfo: Vec<(u32, std::rc::Rc<Vec<Abbrev>>)>,
    /// Operand values (and blob bytes) left to produce.
    budget: usize,
}

impl Parser<'_> {
    fn spend(&mut self, n: usize) -> Result<(), Error> {
        self.budget = self
            .budget
            .checked_sub(n)
            .ok_or_else(|| err("operand budget exhausted"))?;
        Ok(())
    }

    /// The BLOCKINFO abbreviations of a block id, shared (not copied per block entry).
    fn info_abbrevs(&self, id: u32) -> std::rc::Rc<Vec<Abbrev>> {
        self.blockinfo
            .iter()
            .find(|(b, _)| *b == id)
            .map(|(_, a)| a.clone())
            .unwrap_or_default()
    }

    fn read_abbrev_def(&mut self) -> Result<Abbrev, Error> {
        let n = self.r.read_vbr(5)? as usize;
        // each operand costs at least one bit
        if n > self.r.bits_left() {
            return Err(err("abbrev operand count past the end"));
        }
        let mut ops = Vec::with_capacity(n);
        let mut i = 0;
        while i < n {
            let is_literal = self.r.read(1)? == 1;
            if is_literal {
                ops.push(AbbrevOp::Literal(self.r.read_vbr(8)?));
            } else {
                let enc = self.r.read(3)?;
                let op = match enc {
                    1 => {
                        let w = self.r.read_vbr(5)?;
                        if w > 64 {
                            return Err(err(format!("abbrev fixed width {w}")));
                        }
                        AbbrevOp::Fixed(w as u32)
                    }
                    2 => {
                        let w = self.r.read_vbr(5)?;
                        if w > 32 {
                            return Err(err(format!("abbrev VBR width {w}")));
                        }
                        // VBR(0) reads nothing, like LLVM's reader (it treats it as literal 0)
                        if w == 0 {
                            AbbrevOp::Literal(0)
                        } else if w == 1 {
                            return Err(err("abbrev VBR width 1"));
                        } else {
                            AbbrevOp::Vbr(w as u32)
                        }
                    }
                    3 => AbbrevOp::Array,
                    4 => AbbrevOp::Char6,
                    5 => AbbrevOp::Blob,
                    _ => return Err(err(format!("abbrev encoding {enc}"))),
                };
                // LLVM treats Fixed(0) as literal 0 too
                ops.push(match op {
                    AbbrevOp::Fixed(0) => AbbrevOp::Literal(0),
                    o => o,
                });
            }
            i = i.saturating_add(1);
        }
        // validate the shape: Array is second to last with a scalar element; Blob is last
        for (k, op) in ops.iter().enumerate() {
            match op {
                AbbrevOp::Array => {
                    if k.saturating_add(2) != ops.len() {
                        return Err(err("array operand not second to last"));
                    }
                    if matches!(
                        ops.get(k.saturating_add(1)),
                        Some(AbbrevOp::Array | AbbrevOp::Blob)
                    ) {
                        return Err(err("array of arrays or blobs"));
                    }
                }
                AbbrevOp::Blob if k.saturating_add(1) != ops.len() => {
                    return Err(err("blob operand not last"));
                }
                _ => {}
            }
        }
        if ops.is_empty() {
            return Err(err("empty abbreviation"));
        }
        Ok(Abbrev { ops })
    }

    fn read_scalar(&mut self, op: AbbrevOp) -> Result<u64, Error> {
        match op {
            AbbrevOp::Literal(v) => Ok(v),
            AbbrevOp::Fixed(w) => self.r.read(w),
            AbbrevOp::Vbr(w) => self.r.read_vbr(w),
            AbbrevOp::Char6 => {
                let v = self.r.read(6)? as u8;
                Ok(u64::from(match v {
                    0..=25 => b'a'.wrapping_add(v),
                    26..=51 => b'A'.wrapping_add(v.wrapping_sub(26)),
                    52..=61 => b'0'.wrapping_add(v.wrapping_sub(52)),
                    62 => b'.',
                    _ => b'_',
                }))
            }
            AbbrevOp::Array | AbbrevOp::Blob => Err(err("nested array or blob")),
        }
    }

    fn read_abbreviated(&mut self, abbrev: &Abbrev, id: u32) -> Result<Record, Error> {
        let mut vals: Vec<u64> = Vec::new();
        let mut blob = None;
        let mut k = 0;
        while let Some(&op) = abbrev.ops.get(k) {
            match op {
                AbbrevOp::Array => {
                    let len = self.r.read_vbr(6)? as usize;
                    let elt = *abbrev
                        .ops
                        .get(k.saturating_add(1))
                        .ok_or_else(|| err("array without an element"))?;
                    let min_bits = match elt {
                        AbbrevOp::Fixed(w) | AbbrevOp::Vbr(w) => w as usize,
                        AbbrevOp::Char6 => 6,
                        _ => 0,
                    };
                    if len
                        > self
                            .r
                            .bits_left()
                            .checked_div(min_bits)
                            .unwrap_or(usize::MAX)
                    {
                        return Err(err("array length past the end"));
                    }
                    self.spend(len)?;
                    vals.reserve(len);
                    for _ in 0..len {
                        vals.push(self.read_scalar(elt)?);
                    }
                    k = k.saturating_add(2);
                }
                AbbrevOp::Blob => {
                    let len = self.r.read_vbr(6)? as usize;
                    self.r.align32()?;
                    if len > self.r.bits_left() / 8 {
                        return Err(err("blob past the end"));
                    }
                    self.spend(len)?;
                    let start = self.r.bit_pos() / 8;
                    let bytes = start
                        .checked_add(len)
                        .and_then(|e| self.r.data.get(start..e))
                        .ok_or_else(|| err("blob past the end"))?
                        .to_vec();
                    self.r.skip_bytes(len)?;
                    self.r.align32()?;
                    blob = Some(bytes);
                    k = k.saturating_add(1);
                }
                _ => {
                    self.spend(1)?;
                    vals.push(self.read_scalar(op)?);
                    k = k.saturating_add(1);
                }
            }
        }
        let first = *vals
            .first()
            .ok_or_else(|| err("abbreviated record without a code"))?;
        let code = u32::try_from(first).map_err(|_| err("record code wider than 32 bits"))?;
        vals.remove(0);
        Ok(Record {
            code,
            ops: vals,
            blob,
            abbrev: id,
        })
    }

    fn read_unabbreviated(&mut self) -> Result<Record, Error> {
        let code = self.r.read_vbr(6)?;
        let code = u32::try_from(code).map_err(|_| err("record code wider than 32 bits"))?;
        let n = self.r.read_vbr(6)? as usize;
        if n > self.r.bits_left() / 6 {
            return Err(err("operand count past the end"));
        }
        self.spend(n)?;
        let mut ops = Vec::with_capacity(n);
        for _ in 0..n {
            ops.push(self.r.read_vbr(6)?);
        }
        Ok(Record {
            code,
            ops,
            blob: None,
            abbrev: UNABBREV_RECORD as u32,
        })
    }

    /// Read a block's body after ENTER_SUBBLOCK's header.
    fn read_block(&mut self, id: u32, width: u32, depth: usize) -> Result<Block, Error> {
        if depth > MAX_DEPTH {
            return Err(err("blocks nested too deeply"));
        }
        if !(2..=32).contains(&width) {
            return Err(err(format!("abbrev width {width}")));
        }
        // abbreviation IDs 4.. are BLOCKINFO's for this block id, then the block's own
        let info = self.info_abbrevs(id);
        let mut abbrevs: Vec<Abbrev> = Vec::new();
        let mut entries = Vec::new();
        // BLOCKINFO: the block whose abbreviations DEFINE_ABBREV adds to
        let mut cur_bid: Option<u32> = None;
        let start = self.r.bit_pos();
        loop {
            let aid = self.r.read(width)?;
            match aid {
                END_BLOCK => {
                    self.r.align32()?;
                    return Ok(Block {
                        id,
                        entries,
                        abbrev_width: width,
                        body_bits: start..self.r.bit_pos(),
                    });
                }
                ENTER_SUBBLOCK => {
                    let sub = self.r.read_vbr(8)?;
                    let sub = u32::try_from(sub).map_err(|_| err("block id too wide"))?;
                    let w = self.r.read_vbr(4)?;
                    self.r.align32()?;
                    let len_words = self.r.read(32)? as usize;
                    if len_words.saturating_mul(32) > self.r.bits_left() {
                        return Err(err("block length past the end"));
                    }
                    let end = self
                        .r
                        .bit_pos()
                        .saturating_add(len_words.saturating_mul(32));
                    let w = u32::try_from(w).map_err(|_| err("abbrev width"))?;
                    let b = self.read_block(sub, w, depth.saturating_add(1))?;
                    if self.r.bit_pos() != end {
                        return Err(err(format!(
                            "block {sub} ended at bit {} instead of {end}",
                            self.r.bit_pos()
                        )));
                    }
                    self.spend(1)?;
                    entries.push(Entry::Block(b));
                }
                DEFINE_ABBREV => {
                    let a = self.read_abbrev_def()?;
                    self.spend(a.ops.len())?;
                    if id == BLOCKINFO_BLOCK_ID {
                        let bid = cur_bid.ok_or_else(|| err("BLOCKINFO abbrev before SETBID"))?;
                        let slot = match self.blockinfo.iter().position(|(b, _)| *b == bid) {
                            Some(p) => p,
                            None => {
                                self.blockinfo.push((bid, std::rc::Rc::new(Vec::new())));
                                self.blockinfo.len().saturating_sub(1)
                            }
                        };
                        let list = &mut self
                            .blockinfo
                            .get_mut(slot)
                            .ok_or_else(|| err("BLOCKINFO slot"))?
                            .1;
                        if list.len() >= MAX_ABBREVS {
                            return Err(err("too many abbreviations"));
                        }
                        std::rc::Rc::make_mut(list).push(a);
                    } else {
                        if info.len().saturating_add(abbrevs.len()) >= MAX_ABBREVS {
                            return Err(err("too many abbreviations"));
                        }
                        abbrevs.push(a);
                    }
                }
                UNABBREV_RECORD => {
                    let rec = self.read_unabbreviated()?;
                    if id == BLOCKINFO_BLOCK_ID {
                        if rec.code == BLOCKINFO_CODE_SETBID {
                            let b = *rec.ops.first().ok_or_else(|| err("SETBID without id"))?;
                            cur_bid = Some(u32::try_from(b).map_err(|_| err("SETBID id"))?);
                        }
                        // BLOCKNAME / SETRECORDNAME are informative only
                        continue;
                    }
                    entries.push(Entry::Record(rec));
                }
                n => {
                    // n >= 4 here (0..=3 are matched above)
                    let idx = n.saturating_sub(4) as usize;
                    let a = if idx < info.len() {
                        info.get(idx)
                    } else {
                        abbrevs.get(idx.saturating_sub(info.len()))
                    }
                    .ok_or_else(|| err(format!("undefined abbreviation {n} in block {id}")))?;
                    let rec = self.read_abbreviated(a, n as u32)?;
                    if id == BLOCKINFO_BLOCK_ID {
                        if rec.code == BLOCKINFO_CODE_SETBID {
                            let b = *rec.ops.first().ok_or_else(|| err("SETBID without id"))?;
                            cur_bid = Some(u32::try_from(b).map_err(|_| err("SETBID id"))?);
                        }
                        continue;
                    }
                    entries.push(Entry::Record(rec));
                }
            }
        }
    }
}

/// Parse a whole bitcode file: the `BC 0xC0DE` magic (an optional bitcode wrapper header is
/// accepted), then top-level blocks. Returns the top-level blocks (BLOCKINFO excluded).
pub fn parse(bitcode: &[u8]) -> Result<Vec<Block>, Error> {
    let mut data = bitcode;
    // the Darwin-style wrapper: 0x0B17C0DE, version, offset, size, cputype
    let word = |d: &[u8], at: usize| -> Option<u32> {
        Some(u32::from_le_bytes(
            d.get(at..at.checked_add(4)?)?.try_into().ok()?,
        ))
    };
    if data.len() >= 20 && data.get(0..4) == Some(&[0xde, 0xc0, 0x17, 0x0b][..]) {
        let off = word(data, 8).ok_or_else(|| err("bitcode wrapper"))? as usize;
        let size = word(data, 12).ok_or_else(|| err("bitcode wrapper"))? as usize;
        data = off
            .checked_add(size)
            .and_then(|e| data.get(off..e))
            .ok_or_else(|| err("bitcode wrapper past the end"))?;
    }
    if data.get(0..4) != Some(&[b'B', b'C', 0xc0, 0xde][..]) {
        return Err(err("no bitcode magic"));
    }
    let mut p = Parser {
        r: BitReader::new(data),
        blockinfo: Vec::new(),
        budget: data.len().saturating_mul(16).saturating_add(1 << 16),
    };
    p.r.read(32)?;
    let mut out = Vec::new();
    // top level: abbreviation width 2, only ENTER_SUBBLOCK
    while p.r.bits_left() >= 32 {
        let aid = p.r.read(2)?;
        if aid != ENTER_SUBBLOCK {
            // trailing padding (zeros) is allowed
            if aid == END_BLOCK
                && data
                    .get(p.r.bit_pos() / 8..)
                    .is_some_and(|t| t.iter().all(|b| *b == 0))
            {
                break;
            }
            return Err(err(format!("top-level abbreviation {aid}")));
        }
        let id = p.r.read_vbr(8)?;
        let id = u32::try_from(id).map_err(|_| err("block id too wide"))?;
        let w = p.r.read_vbr(4)?;
        p.r.align32()?;
        let len_words = p.r.read(32)? as usize;
        if len_words.saturating_mul(32) > p.r.bits_left() {
            return Err(err("block length past the end"));
        }
        let end = p.r.bit_pos().saturating_add(len_words.saturating_mul(32));
        let w = u32::try_from(w).map_err(|_| err("abbrev width"))?;
        let b = p.read_block(id, w, 0)?;
        if p.r.bit_pos() != end {
            return Err(err("top-level block length mismatch"));
        }
        if id != BLOCKINFO_BLOCK_ID {
            out.push(b);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A tiny bit writer for building test streams.
    pub(crate) struct BitWriter {
        pub out: Vec<u8>,
        cur: u64,
        n: u32,
    }

    impl BitWriter {
        pub fn new() -> Self {
            BitWriter {
                out: Vec::new(),
                cur: 0,
                n: 0,
            }
        }
        pub fn emit(&mut self, v: u64, w: u32) {
            for i in 0..w {
                self.cur |= ((v >> i) & 1) << self.n;
                self.n += 1;
                if self.n == 8 {
                    self.out.push(self.cur as u8);
                    self.cur = 0;
                    self.n = 0;
                }
            }
        }
        pub fn vbr(&mut self, mut v: u64, w: u32) {
            let hi = 1u64 << (w - 1);
            loop {
                if v < hi {
                    self.emit(v, w);
                    return;
                }
                self.emit((v & (hi - 1)) | hi, w);
                v >>= w - 1;
            }
        }
        pub fn align32(&mut self) {
            while self.n != 0 || !self.out.len().is_multiple_of(4) {
                self.emit(0, 1);
            }
        }
    }

    #[test]
    fn fixed_and_vbr() {
        let mut w = BitWriter::new();
        w.emit(5, 3);
        w.vbr(1000, 6);
        w.emit(u64::MAX, 64);
        w.vbr(u64::MAX, 32);
        w.align32();
        let mut r = BitReader::new(&w.out);
        assert_eq!(r.read(3).unwrap(), 5);
        assert_eq!(r.read_vbr(6).unwrap(), 1000);
        assert_eq!(r.read(64).unwrap(), u64::MAX);
        assert_eq!(r.read_vbr(32).unwrap(), u64::MAX);
    }

    #[test]
    fn block_with_abbrev() {
        let mut w = BitWriter::new();
        for b in [b'B', b'C', 0xc0, 0xde] {
            w.emit(u64::from(b), 8);
        }
        // ENTER_SUBBLOCK id 8 width 3
        w.emit(1, 2);
        w.vbr(8, 8);
        w.vbr(3, 4);
        w.align32();
        let len_pos = w.out.len();
        w.emit(0, 32);
        let body_start = w.out.len();
        // DEFINE_ABBREV: [literal 7, array, fixed 64]
        w.emit(2, 3);
        w.vbr(3, 5);
        w.emit(1, 1);
        w.vbr(7, 8);
        w.emit(0, 1);
        w.emit(3, 3);
        w.emit(0, 1);
        w.emit(1, 3);
        w.vbr(64, 5);
        // abbreviated record id 4: 2 elements
        w.emit(4, 3);
        w.vbr(2, 6);
        w.emit(0xdead_beef_0000_0001, 64);
        w.emit(42, 64);
        // unabbreviated record code 2 ops [9]
        w.emit(3, 3);
        w.vbr(2, 6);
        w.vbr(1, 6);
        w.vbr(9, 6);
        w.emit(0, 3);
        w.align32();
        let words = ((w.out.len() - body_start) / 4) as u32;
        w.out[len_pos..len_pos + 4].copy_from_slice(&words.to_le_bytes());
        let blocks = parse(&w.out).unwrap();
        assert_eq!(blocks.len(), 1);
        let recs: Vec<_> = blocks[0].records().collect();
        assert_eq!(recs[0].code, 7);
        assert_eq!(recs[0].ops, vec![0xdead_beef_0000_0001, 42]);
        assert_eq!(recs[1].code, 2);
        assert_eq!(recs[1].ops, vec![9]);
    }

    #[test]
    fn hostile_inputs_do_not_panic() {
        let cases: [&[u8]; 4] = [
            b"",
            b"BC\xc0\xde",
            b"BC\xc0\xde\xff\xff\xff\xff\xff\xff\xff\xff",
            b"BC\xc0\xde\x05\x00\x00\x00\xff\xff\xff\x7f",
        ];
        for c in cases {
            let _ = parse(c);
        }
    }
}

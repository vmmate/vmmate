//! LLVM bitstream writer: fixed and VBR fields, blocks with backpatched lengths, abbreviations
//! (literal, fixed, VBR, array, char6, blob) and unabbreviated records.
//!
//! Written from LLVM's published container description (llvm/docs/BitCodeFormat.rst): bits are
//! packed least significant first into little-endian 32-bit words; abbreviation IDs 0-3 are
//! END_BLOCK, ENTER_SUBBLOCK, DEFINE_ABBREV and UNABBREV_RECORD, defined abbreviations start at 4.

pub const END_BLOCK: u64 = 0;
pub const ENTER_SUBBLOCK: u64 = 1;
pub const DEFINE_ABBREV: u64 = 2;
pub const UNABBREV_RECORD: u64 = 3;
pub const FIRST_APPLICATION_ABBREV: u32 = 4;

/// One operand of an abbreviation definition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AbbrevOp {
    Literal(u64),
    Fixed(u32),
    Vbr(u32),
    /// An array; the element encoding is the next (and last) operand.
    Array,
    Char6,
    Blob,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Abbrev(pub Vec<AbbrevOp>);

struct OpenBlock {
    /// Bit position of the block's length word.
    len_word_bit: usize,
    outer_width: u32,
    outer_abbrevs: Vec<Abbrev>,
}

/// A bitstream under construction.
pub struct BitWriter {
    out: Vec<u8>,
    cur: u64,
    nbits: u32,
    width: u32,
    abbrevs: Vec<Abbrev>,
    stack: Vec<OpenBlock>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AbbrevError(pub &'static str);

impl std::fmt::Display for AbbrevError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "record does not fit its abbreviation: {}", self.0)
    }
}

impl std::error::Error for AbbrevError {}

impl Default for BitWriter {
    fn default() -> Self {
        Self::new()
    }
}

impl BitWriter {
    pub fn new() -> Self {
        BitWriter {
            out: Vec::new(),
            cur: 0,
            nbits: 0,
            width: 2,
            abbrevs: Vec::new(),
            stack: Vec::new(),
        }
    }

    /// Current position in bits from the start of the stream.
    pub fn bit_pos(&self) -> usize {
        self.out.len() * 8 + self.nbits as usize
    }

    /// Emit the low "width" bits of v (width 0..=64).
    pub fn emit(&mut self, v: u64, width: u32) {
        debug_assert!(width <= 64);
        if width == 0 {
            return;
        }
        let v = if width == 64 {
            v
        } else {
            v & ((1u64 << width) - 1)
        };
        if width > 32 {
            self.emit(v & 0xffff_ffff, 32);
            self.emit(v >> 32, width - 32);
            return;
        }
        self.cur |= v << self.nbits;
        self.nbits += width;
        while self.nbits >= 32 {
            self.out.extend_from_slice(&(self.cur as u32).to_le_bytes());
            self.cur >>= 32;
            self.nbits -= 32;
        }
    }

    /// Emit v as a variable-width integer with chunks of "width" bits (2..=32).
    pub fn emit_vbr(&mut self, mut v: u64, width: u32) {
        debug_assert!((2..=32).contains(&width));
        // a 1-bit VBR has no payload bit and would never terminate; LLVM rejects it too
        let width = width.clamp(2, 32);
        let hi = 1u64 << (width - 1);
        while v >= hi {
            self.emit((v & (hi - 1)) | hi, width);
            v >>= width - 1;
        }
        self.emit(v, width);
    }

    /// Pad with zero bits to the next 32-bit boundary.
    pub fn align32(&mut self) {
        if self.nbits > 0 {
            self.emit(0, 32 - self.nbits);
        }
    }

    pub fn enter_block(&mut self, block_id: u32, abbrev_width: u32) {
        debug_assert!((2..=32).contains(&abbrev_width));
        // abbreviation ids 0-3 need 2 bits; a width of 0 would write no ids at all
        let abbrev_width = abbrev_width.clamp(2, 32);
        self.emit(ENTER_SUBBLOCK, self.width);
        self.emit_vbr(u64::from(block_id), 8);
        self.emit_vbr(u64::from(abbrev_width), 4);
        self.align32();
        let len_word_bit = self.bit_pos();
        self.emit(0, 32);
        self.stack.push(OpenBlock {
            len_word_bit,
            outer_width: self.width,
            outer_abbrevs: std::mem::take(&mut self.abbrevs),
        });
        self.width = abbrev_width;
    }

    pub fn exit_block(&mut self) {
        self.emit(END_BLOCK, self.width);
        self.align32();
        let Some(open) = self.stack.pop() else {
            debug_assert!(false, "exit_block without a block");
            return;
        };
        let words = (self.bit_pos() - open.len_word_bit - 32) / 32;
        self.backpatch32(open.len_word_bit, words as u32);
        self.width = open.outer_width;
        self.abbrevs = open.outer_abbrevs;
    }

    /// Overwrite 32 bits at an already-written bit position (any alignment).
    pub fn backpatch32(&mut self, bit: usize, v: u32) {
        for i in 0..32 {
            let b = bit + i;
            let mask = 1u8 << (b % 8);
            let set = (v >> i) & 1 == 1;
            if let Some(slot) = self.out.get_mut(b / 8) {
                if set {
                    *slot |= mask;
                } else {
                    *slot &= !mask;
                }
            } else {
                let m = 1u64 << (b - self.out.len() * 8);
                if set {
                    self.cur |= m;
                } else {
                    self.cur &= !m;
                }
            }
        }
    }

    /// Define an abbreviation in the current block; returns its ID.
    pub fn define_abbrev(&mut self, abbrev: Abbrev) -> u32 {
        self.emit_abbrev_def(&abbrev);
        self.abbrevs.push(abbrev);
        FIRST_APPLICATION_ABBREV + self.abbrevs.len() as u32 - 1
    }

    fn emit_abbrev_def(&mut self, abbrev: &Abbrev) {
        self.emit(DEFINE_ABBREV, self.width);
        self.emit_vbr(abbrev.0.len() as u64, 5);
        for op in &abbrev.0 {
            match *op {
                AbbrevOp::Literal(v) => {
                    self.emit(1, 1);
                    self.emit_vbr(v, 8);
                }
                AbbrevOp::Fixed(w) => {
                    self.emit(0, 1);
                    self.emit(1, 3);
                    self.emit_vbr(u64::from(w), 5);
                }
                AbbrevOp::Vbr(w) => {
                    self.emit(0, 1);
                    self.emit(2, 3);
                    self.emit_vbr(u64::from(w), 5);
                }
                AbbrevOp::Array => {
                    self.emit(0, 1);
                    self.emit(3, 3);
                }
                AbbrevOp::Char6 => {
                    self.emit(0, 1);
                    self.emit(4, 3);
                }
                AbbrevOp::Blob => {
                    self.emit(0, 1);
                    self.emit(5, 3);
                }
            }
        }
    }

    /// An unabbreviated record: code, operand count and operands as VBR6.
    pub fn record(&mut self, code: u32, ops: &[u64]) {
        self.emit(UNABBREV_RECORD, self.width);
        self.emit_vbr(u64::from(code), 6);
        self.emit_vbr(ops.len() as u64, 6);
        for &op in ops {
            self.emit_vbr(op, 6);
        }
    }

    /// A record through abbreviation "id". vals is the code followed by the operands; a blob
    /// operand takes its bytes from "blob". Returns the bit position of every scalar operand
    /// written with a fixed encoding, so a caller can backpatch a placeholder.
    pub fn record_abbrev(
        &mut self,
        id: u32,
        vals: &[u64],
        blob: Option<&[u8]>,
    ) -> Result<Vec<usize>, AbbrevError> {
        let idx = id
            .checked_sub(FIRST_APPLICATION_ABBREV)
            .ok_or(AbbrevError("not an application abbreviation"))? as usize;
        let abbrev = self
            .abbrevs
            .get(idx)
            .cloned()
            .ok_or(AbbrevError("undefined abbreviation"))?;
        check_shape(&abbrev, vals, blob)?;
        self.emit(u64::from(id), self.width);
        let mut fixed_at = Vec::new();
        let mut vi = 0usize;
        let mut ops = abbrev.0.iter();
        while let Some(op) = ops.next() {
            match *op {
                AbbrevOp::Array => {
                    let elt = *ops.next().ok_or(AbbrevError("array without element"))?;
                    let rest = vals.get(vi..).unwrap_or(&[]);
                    self.emit_vbr(rest.len() as u64, 6);
                    for &v in rest {
                        self.emit_scalar(elt, v);
                    }
                    vi = vals.len();
                }
                AbbrevOp::Blob => {
                    let bytes = blob.unwrap_or(&[]);
                    self.emit_vbr(bytes.len() as u64, 6);
                    self.align32();
                    for &b in bytes {
                        self.emit(u64::from(b), 8);
                    }
                    self.align32();
                }
                scalar => {
                    let v = vals.get(vi).copied().unwrap_or(0);
                    if let AbbrevOp::Fixed(_) = scalar {
                        fixed_at.push(self.bit_pos());
                    }
                    self.emit_scalar(scalar, v);
                    vi += 1;
                }
            }
        }
        Ok(fixed_at)
    }

    fn emit_scalar(&mut self, op: AbbrevOp, v: u64) {
        match op {
            AbbrevOp::Fixed(w) => self.emit(v, w),
            AbbrevOp::Vbr(w) => self.emit_vbr(v, w),
            AbbrevOp::Char6 => self.emit(char6(v).unwrap_or(0), 6),
            AbbrevOp::Literal(_) | AbbrevOp::Array | AbbrevOp::Blob => {}
        }
    }

    /// Finish: every block must be closed; pads to a whole word.
    pub fn finish(mut self) -> Vec<u8> {
        debug_assert!(self.stack.is_empty(), "unclosed block");
        self.align32();
        self.out
    }
}

/// Check a record against an abbreviation before anything is written, so a mismatch leaves the
/// stream untouched.
fn check_shape(abbrev: &Abbrev, vals: &[u64], blob: Option<&[u8]>) -> Result<(), AbbrevError> {
    let scalar_ok = |op: AbbrevOp, v: u64| -> Result<(), AbbrevError> {
        match op {
            AbbrevOp::Literal(l) if l != v => Err(AbbrevError("literal mismatch")),
            AbbrevOp::Fixed(w) if w < 64 && v >> w != 0 => {
                Err(AbbrevError("value wider than its fixed field"))
            }
            AbbrevOp::Fixed(w) if w > 64 => Err(AbbrevError("fixed field wider than 64")),
            AbbrevOp::Vbr(w) if !(2..=32).contains(&w) => Err(AbbrevError("bad VBR width")),
            AbbrevOp::Char6 if char6(v).is_none() => Err(AbbrevError("not a char6 character")),
            AbbrevOp::Array | AbbrevOp::Blob => Err(AbbrevError("array or blob as an element")),
            _ => Ok(()),
        }
    };
    let mut vi = 0usize;
    let mut ops = abbrev.0.iter().peekable();
    while let Some(&op) = ops.next() {
        match op {
            AbbrevOp::Array => {
                let &elt = ops.next().ok_or(AbbrevError("array without element"))?;
                if ops.peek().is_some() {
                    return Err(AbbrevError("array is not the last operand"));
                }
                for &v in vals.get(vi..).unwrap_or(&[]) {
                    scalar_ok(elt, v)?;
                }
                vi = vals.len();
            }
            AbbrevOp::Blob => {
                if blob.is_none() {
                    return Err(AbbrevError("blob operand without bytes"));
                }
                if ops.peek().is_some() {
                    return Err(AbbrevError("blob is not the last operand"));
                }
            }
            scalar => {
                let v = *vals.get(vi).ok_or(AbbrevError("too few operands"))?;
                scalar_ok(scalar, v)?;
                vi += 1;
            }
        }
    }
    if vi != vals.len() {
        return Err(AbbrevError("too many operands"));
    }
    Ok(())
}

/// The char6 code of a character: a-z 0-25, A-Z 26-51, 0-9 52-61, '.' 62, '_' 63.
pub fn char6(c: u64) -> Option<u64> {
    let c = u8::try_from(c).ok()?;
    Some(match c {
        b'a'..=b'z' => u64::from(c - b'a'),
        b'A'..=b'Z' => u64::from(c - b'A') + 26,
        b'0'..=b'9' => u64::from(c - b'0') + 52,
        b'.' => 62,
        b'_' => 63,
        _ => return None,
    })
}

pub fn is_char6(s: &[u8]) -> bool {
    s.iter().all(|&c| char6(u64::from(c)).is_some())
}

/// Signed VBR convention of LLVM records: the sign goes in bit 0.
pub fn signed_vbr(v: i64) -> u64 {
    if v >= 0 {
        (v as u64) << 1
    } else {
        (v.unsigned_abs() << 1) | 1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg_attr(debug_assertions, should_panic)]
    fn enter_block_clamps_abbrev_width() {
        let mut w = BitWriter::new();
        w.enter_block(8, 0);
        assert_eq!(w.width, 2);
        w.exit_block();
        let mut w = BitWriter::new();
        w.enter_block(8, 40);
        assert_eq!(w.width, 32);
    }

    #[test]
    fn fixed_and_vbr_pack_lsb_first() {
        let mut w = BitWriter::new();
        w.emit(0b101, 3);
        w.emit_vbr(100, 6);
        let b = w.finish();
        assert_eq!(b.len(), 4);
        let word = u32::from_le_bytes(b[..4].try_into().unwrap());
        assert_eq!(word & 7, 0b101);
        assert_eq!((word >> 3) & 0x3f, (100 & 31) | 32);
        assert_eq!((word >> 9) & 0x3f, 100 >> 5);
    }

    #[test]
    fn wide_fixed_fields_split_correctly() {
        let mut w = BitWriter::new();
        w.emit(1, 1);
        w.emit(0xdead_beef_1234_5678, 64);
        let b = w.finish();
        let lo = u64::from_le_bytes(b[..8].try_into().unwrap());
        assert_eq!(lo >> 1, 0xdead_beef_1234_5678 & (u64::MAX >> 1));
        assert_eq!(b[8] & 1, 1);
    }

    #[test]
    fn block_length_is_backpatched_in_words() {
        let mut w = BitWriter::new();
        w.enter_block(8, 3);
        w.record(1, &[2]);
        w.exit_block();
        let b = w.finish();
        let len = u32::from_le_bytes(b[4..8].try_into().unwrap());
        assert_eq!(len as usize * 4 + 8, b.len());
    }

    #[test]
    fn backpatch_across_unflushed_bits() {
        let mut w = BitWriter::new();
        w.emit(0, 5);
        let at = w.bit_pos();
        w.emit(0, 32);
        w.emit(0, 3);
        w.backpatch32(at, 0x8000_0001);
        let b = w.finish();
        let v = u64::from_le_bytes(b[..8].try_into().unwrap());
        assert_eq!((v >> 5) as u32, 0x8000_0001);
    }

    #[test]
    fn abbreviated_record_checks_its_shape() {
        let mut w = BitWriter::new();
        w.enter_block(17, 4);
        let id = w.define_abbrev(Abbrev(vec![AbbrevOp::Literal(7), AbbrevOp::Fixed(4)]));
        assert_eq!(id, 4);
        let before = w.bit_pos();
        assert!(w.record_abbrev(id, &[7, 16], None).is_err());
        assert!(w.record_abbrev(id, &[6, 1], None).is_err());
        assert!(w.record_abbrev(id, &[7], None).is_err());
        assert!(w.record_abbrev(id, &[7, 1, 1], None).is_err());
        assert!(w.record_abbrev(5, &[7, 1], None).is_err());
        assert_eq!(w.bit_pos(), before, "a rejected record writes nothing");
        assert_eq!(w.record_abbrev(id, &[7, 3], None).unwrap().len(), 1);
        w.exit_block();
    }

    #[test]
    fn char6_table() {
        assert_eq!(char6(u64::from(b'a')), Some(0));
        assert_eq!(char6(u64::from(b'Z')), Some(51));
        assert_eq!(char6(u64::from(b'9')), Some(61));
        assert_eq!(char6(u64::from(b'.')), Some(62));
        assert_eq!(char6(u64::from(b'_')), Some(63));
        assert_eq!(char6(u64::from(b'-')), None);
        assert_eq!(char6(1000), None);
    }

    #[test]
    fn signed_vbr_sign_bit() {
        assert_eq!(signed_vbr(0), 0);
        assert_eq!(signed_vbr(3), 6);
        assert_eq!(signed_vbr(-1), 3);
        assert_eq!(signed_vbr(i64::MIN), 1);
    }
}

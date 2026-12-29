//! Lazy arithmetic flags.
//!
//! Most x86 flag results are never read: an instruction records its operands and result and the
//! six status flags are computed only when something consumes them (Jcc, SETcc, CMOVcc, ADC,
//! PUSHF, a context read). The JIT keeps the same four words in host registers.
//!
//! `op` = kind | (operand size in bytes << 8). While `op` is [`MATERIALIZED`], `rflags` holds every
//! flag; otherwise `rflags` holds the non-arithmetic bits (DF, ...) and, for INC/DEC, the
//! preserved CF.

use crate::state::fl;

pub const MATERIALIZED: u64 = 0;
pub const ADD: u64 = 1;
pub const SUB: u64 = 2;
pub const LOGIC: u64 = 3;
pub const INC: u64 = 4;
pub const DEC: u64 = 5;
pub const SHL: u64 = 6;
pub const SHR: u64 = 7;
pub const SAR: u64 = 8;
pub const ADC: u64 = 9;
pub const SBB: u64 = 10;
/// NZCV-CARRIER: the flags as generated code carries them across
/// block edges. `src2` holds host NZCV as MRS returns it (bits 31..28: N = SF, Z = ZF,
/// C = NOT CF, V = OF), `res` the PF source (PF: even parity of its low byte) and `src1` the
/// AF source (AF: bit 4 of `src1 ^ res`). Its size is always 8.
pub const NZCV: u64 = 11;
/// [`NZCV`]'s `op` (kind | size 8 << 8), as generated code compares it.
pub const NZCV_OP: u64 = NZCV | 8 << 8;

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FlagState {
    pub op: u64,
    pub res: u64,
    pub src1: u64,
    pub src2: u64,
    pub rflags: u64,
}

impl Default for FlagState {
    fn default() -> Self {
        Self::new()
    }
}

#[inline]
pub const fn size_mask(size: u64) -> u64 {
    if size >= 8 {
        u64::MAX
    } else {
        (1u64 << (size * 8)) - 1
    }
}

#[inline]
const fn sign_bit(size: u64) -> u64 {
    1u64 << (size * 8 - 1)
}

/// x86 condition codes (the low nibble of Jcc/SETcc/CMOVcc).
pub mod cc {
    pub const O: u8 = 0;
    pub const NO: u8 = 1;
    pub const B: u8 = 2;
    pub const AE: u8 = 3;
    pub const E: u8 = 4;
    pub const NE: u8 = 5;
    pub const BE: u8 = 6;
    pub const A: u8 = 7;
    pub const S: u8 = 8;
    pub const NS: u8 = 9;
    pub const P: u8 = 10;
    pub const NP: u8 = 11;
    pub const L: u8 = 12;
    pub const GE: u8 = 13;
    pub const LE: u8 = 14;
    pub const G: u8 = 15;
}

impl FlagState {
    pub const fn new() -> Self {
        FlagState {
            op: MATERIALIZED,
            res: 0,
            src1: 0,
            src2: 0,
            rflags: 0,
        }
    }

    #[inline]
    pub fn set(&mut self, kind: u64, size: u64, res: u64, src1: u64, src2: u64) {
        let m = size_mask(size);
        self.op = kind | (size << 8);
        self.res = res & m;
        self.src1 = src1 & m;
        self.src2 = src2 & m;
    }

    /// Record INC/DEC: CF is preserved, so it is materialized into `rflags` first.
    #[inline]
    pub fn set_incdec(&mut self, dec: bool, size: u64, res: u64, src: u64) {
        let cf = self.cf();
        self.rflags = (self.rflags & !fl::CF) | cf as u64;
        self.set(if dec { DEC } else { INC }, size, res, src, 1);
    }

    /// Record MUL/IMUL flags from the low `size`-byte result `lo` and `overflow` (CF = OF =
    /// overflow, SF/ZF/PF from `lo`, AF = 0, non-arithmetic RFLAGS bits preserved).
    #[inline]
    pub fn set_mul(&mut self, size: u64, lo: u64, overflow: bool) {
        self.set(LOGIC, size, lo, 0, 0);
        let mut r = self.rflags() & !(fl::CF | fl::OF);
        if overflow {
            r |= fl::CF | fl::OF;
        }
        self.set_rflags(r);
    }

    /// Recompute signed IMUL flags from inputs `a`, `b` at `size` bytes (4 or 8). Single source
    /// of truth shared by `crate::interp` and `statemap::apply_flags`; async-signal-safe.
    #[inline]
    pub fn set_imul(&mut self, size: u64, a: u64, b: u64) {
        let p = (sext(a, size) as i64 as i128) * (sext(b, size) as i64 as i128);
        let lo = p as u64 & size_mask(size);
        self.set_mul(size, lo, p != sext(lo, size) as i64 as i128);
    }

    /// The same flags in [`NZCV`] form (NZCV-CARRIER: what generated code expects at a block
    /// entry). `rflags` keeps the whole RFLAGS value, so its non-arithmetic bits stay, and code
    /// that reads the word after a materialisation still finds every flag there.
    pub fn to_nzcv(&mut self) {
        if self.op == NZCV_OP {
            return;
        }
        let f = self.rflags();
        let bit = |m: u64| (f & m != 0) as u64;
        let res = bit(fl::PF) ^ 1;
        self.rflags = f;
        self.op = NZCV_OP;
        self.src2 =
            bit(fl::SF) << 31 | bit(fl::ZF) << 30 | (bit(fl::CF) ^ 1) << 29 | bit(fl::OF) << 28;
        self.res = res;
        self.src1 = res ^ bit(fl::AF) << 4;
    }

    pub fn set_rflags(&mut self, v: u64) {
        self.op = MATERIALIZED;
        self.rflags = v;
    }

    /// Replace only the given arithmetic bits (materializing the others).
    pub fn set_bits(&mut self, mask: u64, value: u64) {
        let cur = self.rflags();
        self.set_rflags((cur & !mask) | (value & mask));
    }

    #[inline]
    fn kind(&self) -> u64 {
        self.op & 0xff
    }
    #[inline]
    fn size(&self) -> u64 {
        self.op >> 8
    }

    pub fn cf(&self) -> bool {
        let (a, b, r, s) = (self.src1, self.src2, self.res, self.size());
        match self.kind() {
            MATERIALIZED | INC | DEC => self.rflags & fl::CF != 0,
            NZCV => b & 1 << 29 == 0,
            ADD => r < a,
            SUB => a < b,
            ADC => {
                let cin = r.wrapping_sub(a).wrapping_sub(b) & size_mask(s);
                r < a || (cin != 0 && r == a)
            }
            SBB => {
                let cin = a.wrapping_sub(b).wrapping_sub(r) & size_mask(s);
                a < b || (cin != 0 && a == b)
            }
            LOGIC => false,
            SHL => {
                let bits = s * 8;
                b != 0 && b <= bits && (a >> (bits - b)) & 1 != 0
            }
            SHR => b != 0 && b <= s * 8 && (a >> (b - 1)) & 1 != 0,
            SAR => {
                if b == 0 {
                    false
                } else {
                    let sx = sext(a, s) as i64;
                    (sx >> (b - 1).min(63)) & 1 != 0
                }
            }
            _ => false,
        }
    }

    pub fn zf(&self) -> bool {
        match self.kind() {
            MATERIALIZED => self.rflags & fl::ZF != 0,
            NZCV => self.src2 & 1 << 30 != 0,
            _ => self.res == 0,
        }
    }

    pub fn sf(&self) -> bool {
        match self.kind() {
            MATERIALIZED => self.rflags & fl::SF != 0,
            NZCV => self.src2 & 1 << 31 != 0,
            _ => self.res & sign_bit(self.size()) != 0,
        }
    }

    pub fn pf(&self) -> bool {
        match self.kind() {
            MATERIALIZED => self.rflags & fl::PF != 0,
            _ => (self.res as u8).count_ones().is_multiple_of(2),
        }
    }

    pub fn af(&self) -> bool {
        let (a, b, r) = (self.src1, self.src2, self.res);
        match self.kind() {
            MATERIALIZED => self.rflags & fl::AF != 0,
            ADD | SUB | ADC | SBB | INC | DEC => (a ^ b ^ r) & 0x10 != 0,
            NZCV => (a ^ r) & 0x10 != 0,
            _ => false,
        }
    }

    pub fn of(&self) -> bool {
        let (a, b, r, s) = (self.src1, self.src2, self.res, self.size());
        let sb = match s {
            0 => return self.rflags & fl::OF != 0,
            _ => sign_bit(s),
        };
        match self.kind() {
            MATERIALIZED => self.rflags & fl::OF != 0,
            NZCV => b & 1 << 28 != 0,
            ADD | ADC | INC => (a ^ r) & (b ^ r) & sb != 0,
            SUB | SBB | DEC => (a ^ b) & (a ^ r) & sb != 0,
            LOGIC | SAR => false,
            SHL => ((r & sb) != 0) ^ self.cf(),
            SHR => a & sb != 0,
            _ => false,
        }
    }

    /// The full RFLAGS value (without the reserved bit 1).
    pub fn rflags(&self) -> u64 {
        if self.kind() == MATERIALIZED {
            return self.rflags;
        }
        let mut f = self.rflags & !fl::ARITH;
        f |= self.cf() as u64;
        f |= (self.pf() as u64) << 2;
        f |= (self.af() as u64) << 4;
        f |= (self.zf() as u64) << 6;
        f |= (self.sf() as u64) << 7;
        f |= (self.of() as u64) << 11;
        f
    }

    /// Evaluate condition code `c` (0..15).
    pub fn cond(&self, c: u8) -> bool {
        // Fast path for the dominant CMP/SUB producer.
        if self.kind() == SUB {
            let s = self.size();
            let (a, b) = (self.src1, self.src2);
            let (sa, sbv) = (sext(a, s) as i64, sext(b, s) as i64);
            let r = match c >> 1 {
                1 => a < b,
                2 => a == b,
                3 => a <= b,
                6 => sa < sbv,
                7 => sa <= sbv,
                _ => return self.cond_slow(c),
            };
            return r ^ (c & 1 != 0);
        }
        self.cond_slow(c)
    }

    fn cond_slow(&self, c: u8) -> bool {
        let r = match c >> 1 {
            0 => self.of(),
            1 => self.cf(),
            2 => self.zf(),
            3 => self.cf() || self.zf(),
            4 => self.sf(),
            5 => self.pf(),
            6 => self.sf() != self.of(),
            _ => self.zf() || (self.sf() != self.of()),
        };
        r ^ (c & 1 != 0)
    }
}

/// Sign-extend the low `size` bytes of `v`.
#[inline]
pub fn sext(v: u64, size: u64) -> u64 {
    match size {
        1 => v as u8 as i8 as i64 as u64,
        2 => v as u16 as i16 as i64 as u64,
        4 => v as u32 as i32 as i64 as u64,
        _ => v,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sub_flags() {
        let mut f = FlagState::new();
        f.set(SUB, 4, 1u64.wrapping_sub(2), 1, 2);
        assert!(f.cf() && f.sf() && !f.zf() && !f.of());
        assert!(f.cond(cc::B) && f.cond(cc::L) && !f.cond(cc::G));
        f.set(SUB, 1, 0x80u64.wrapping_sub(1), 0x80, 1);
        assert!(f.of() && !f.sf() && !f.cf());
    }

    #[test]
    fn adc_sbb_carry_recovery() {
        let mut f = FlagState::new();
        // 0xff + 0xff + 1 = 0x1ff -> res 0xff == a, CF from carry-in path
        f.set(ADC, 1, 0x1ff, 0xff, 0xff);
        assert!(f.cf());
        f.set(SBB, 1, 0u64.wrapping_sub(1), 5, 5); // 5 - 5 - 1
        assert!(f.cf());
    }

    #[test]
    fn set_mul_and_set_imul_exact() {
        let mut f = FlagState::new();
        f.set_rflags(fl::DF | fl::AF | fl::CF | fl::OF);
        // 32-bit non-overflow, positive, even parity (6*7 = 42 = 0b101010 -> 3 ones = odd PF=0)
        f.set_imul(4, 0xffff_ffff_0000_0006, 0xdead_beef_0000_0007);
        assert_eq!(f.op, MATERIALIZED);
        assert_eq!(
            f.rflags() & (fl::ARITH | fl::DF),
            fl::DF,
            "32-bit 6*7 flags: {:#x}",
            f.rflags()
        );
        // 32-bit overflow: 0x7fff_ffff * 2 = 0xffff_fffe (SF=1, CF=1, OF=1, low byte 0xfe = 7 ones PF=0)
        f.set_imul(4, 0x7fff_ffff, 2);
        assert_eq!(
            f.rflags() & (fl::ARITH | fl::DF),
            fl::CF | fl::OF | fl::SF | fl::DF
        );
        // 32-bit zero: ZF=1, PF=1, CF=OF=SF=AF=0, DF preserved
        f.set_imul(4, 0, 0x8000_0000);
        assert_eq!(f.rflags() & (fl::ARITH | fl::DF), fl::ZF | fl::PF | fl::DF);
        // 64-bit overflow: i64::MIN * -1 -> lo = i64::MIN (0x8000...0000, low byte 0 -> PF=1, SF=1, CF=OF=1)
        f.set_imul(8, i64::MIN as u64, u64::MAX);
        assert_eq!(
            f.rflags() & (fl::ARITH | fl::DF),
            fl::CF | fl::OF | fl::SF | fl::PF | fl::DF
        );
        // 64-bit non-overflow negative: -3 * 5 = -15 (low byte 0xf1 -> 5 ones -> PF=0, SF=1)
        f.set_imul(8, (-3i64) as u64, 5);
        assert_eq!(f.rflags() & (fl::ARITH | fl::DF), fl::SF | fl::DF);
    }
}

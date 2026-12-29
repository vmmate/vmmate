//! Minimal AArch64 instruction encoder for the JIT (encodings from the Arm ARM, cross-checked
//! against clang's assembler in the tests).

use super::profile::cause;

/// A general purpose register number: 0..30, [`ZR`] or [`SP`].
pub type R = u32;
/// A SIMD/FP register number (0..31).
pub type V = u32;

/// Register 31 where it reads as zero: register forms, flag-setting results, a load's or
/// store's data register.
pub const ZR: R = 31;
/// Register 31 where it is the stack pointer: ADD/SUB (immediate, extended register) and a
/// load's or store's base. Its own value, so the encoder can tell the two apart: XZR in such a
/// field encodes SP (tier 2's `cmp sp, #0` for a known-zero CF), SP elsewhere
/// encodes XZR.
pub const SP: R = 32;

/// A field where register 31 is SP: XZR there is a bug.
#[inline(always)]
fn sp(r: R) -> u32 {
    debug_assert!(r != ZR && r <= SP, "x{r} where register 31 means SP");
    r.min(31)
}

/// A field where register 31 is XZR: SP there is a bug.
#[inline(always)]
fn zr(r: R) -> u32 {
    debug_assert!(r < SP, "SP where register 31 means XZR");
    r.min(31)
}

/// The permutes of [`Asm::perm`] (their opcode field).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Perm {
    Uzp1 = 1,
    Trn1 = 2,
    Zip1 = 3,
    Uzp2 = 5,
    Trn2 = 6,
    Zip2 = 7,
}

/// AArch64 condition codes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum Cond {
    Eq = 0,
    Ne = 1,
    Hs = 2,
    Lo = 3,
    Mi = 4,
    Pl = 5,
    Vs = 6,
    Vc = 7,
    Hi = 8,
    Ls = 9,
    Ge = 10,
    Lt = 11,
    Gt = 12,
    Le = 13,
    Al = 14,
}

impl Cond {
    pub fn invert(self) -> Cond {
        match self {
            Cond::Eq => Cond::Ne,
            Cond::Ne => Cond::Eq,
            Cond::Hs => Cond::Lo,
            Cond::Lo => Cond::Hs,
            Cond::Mi => Cond::Pl,
            Cond::Pl => Cond::Mi,
            Cond::Vs => Cond::Vc,
            Cond::Vc => Cond::Vs,
            Cond::Hi => Cond::Ls,
            Cond::Ls => Cond::Hi,
            Cond::Ge => Cond::Lt,
            Cond::Lt => Cond::Ge,
            Cond::Gt => Cond::Le,
            Cond::Le => Cond::Gt,
            Cond::Al => Cond::Al,
        }
    }
}

/// Encode a logical (bitmask) immediate for a `bits`-wide operation; None if not encodable.
/// Returns (N, immr, imms).
pub fn logical_imm(value: u64, bits: u32) -> Option<(u32, u32, u32)> {
    let v = if bits == 32 {
        value & 0xffff_ffff
    } else {
        value
    };
    if bits == 32 && v == 0
        || v == 0
        || (bits == 64 && v == u64::MAX)
        || (bits == 32 && v == 0xffff_ffff)
    {
        return None;
    }
    // Find the smallest repeating element size.
    let mut size = bits;
    while size > 2 {
        let half = size / 2;
        let mask = (1u64 << half) - 1;
        if (v & mask) != ((v >> half) & mask) {
            break;
        }
        size = half;
    }
    let mask = if size == 64 {
        u64::MAX
    } else {
        (1u64 << size) - 1
    };
    let elem = v & mask;
    // elem must be a rotated run of ones
    let ones = elem.count_ones();
    if ones == 0 || ones == size {
        return None;
    }
    // rotation: find r such that ror(elem, r) == (1<<ones)-1 (ones at the bottom)
    let run = (1u64 << ones) - 1;
    let mut rot = None;
    for r in 0..size {
        let rotated = if r == 0 {
            elem
        } else {
            ((elem >> r) | (elem << (size - r))) & mask
        };
        if rotated == run {
            rot = Some(r);
            break;
        }
    }
    let r = rot?;
    // immr = rotation to the right that turns the run into elem: elem = ror(run, immr)
    let immr = (size - r) % size;
    let n = if size == 64 { 1 } else { 0 };
    let imms = match size {
        64 => ones - 1,
        _ => ((!(size * 2 - 1)) & 0x3f) | (ones - 1),
    };
    Some((n, immr, imms & 0x3f))
}

/// Code buffer with AArch64 emitters. Positions are byte offsets.
#[derive(Default)]
pub struct Asm {
    pub code: Vec<u32>,
    /// Diagnostic cause tags (`VMMATE_X86_WALLPROF_TAGS`, x86-emulator.md 10.46): runs of
    /// (first word, cause, opcode class) in word order, [`super::profile::cause`] and
    /// [`super::profile::class`]. None: not recorded. Only [`Asm::tag`] and its kin write it
    /// and nothing reads it while translating, so it cannot change the code.
    pub tags: Option<Vec<(u32, u8, u8)>>,
    /// The (cause, class) words emitted now get (kept only while tags are recorded).
    cur: (u8, u8),
    /// [`Asm::fix_bcond`] out of reach (± this many words: 1 << 18 for the imm19 field, less
    /// under a test hook), or [`Asm::fix_tbz`] out of its imm14 reach, sets [`Asm::lost_reach`]
    /// instead of panicking (a function unit's translation, given up for a block then, or a
    /// long block's, translated again at `Config::max_block_insts`: translate.rs). None: out of
    /// reach panics.
    pub soft_reach: Option<i64>,
    pub lost_reach: bool,
}

macro_rules! rrr {
    ($name:ident, $op64:expr, $op32:expr) => {
        pub fn $name(&mut self, sf: bool, rd: R, rn: R, rm: R) {
            self.e((if sf { $op64 } else { $op32 }) | zr(rm) << 16 | zr(rn) << 5 | zr(rd));
        }
    };
}

macro_rules! vvv {
    ($name:ident, $op:expr) => {
        /// Vector op with element size `sz` (0=B, 1=H, 2=S, 3=D), Q=1.
        pub fn $name(&mut self, sz: u32, vd: V, vn: V, vm: V) {
            self.e($op | sz << 22 | vm << 16 | vn << 5 | vd);
        }
    };
}

macro_rules! vlogic {
    ($name:ident, $op:expr) => {
        pub fn $name(&mut self, vd: V, vn: V, vm: V) {
            self.e($op | vm << 16 | vn << 5 | vd);
        }
    };
}

fn lse_size(size: u8) -> u32 {
    match size {
        1 => 0,
        2 => 1,
        4 => 2,
        _ => 3,
    }
}

impl Asm {
    pub fn new() -> Self {
        Self::with_code(Vec::new())
    }
    /// An empty buffer reusing `code`'s allocation (256 words reserved when it has none).
    pub fn with_code(mut code: Vec<u32>) -> Self {
        code.clear();
        code.reserve(256);
        Asm {
            code,
            tags: None,
            cur: (0, 0),
            soft_reach: None,
            lost_reach: false,
        }
    }
    /// Start recording cause tags ([`Asm::tags`]).
    pub fn record_tags(&mut self) {
        self.tags = Some(Vec::with_capacity(32));
    }
    /// The words emitted from here on have `cause` (the class unchanged); returns what they
    /// had, for [`Asm::untag`]. Without recording: nothing.
    #[inline]
    pub fn tag(&mut self, cause: u8) -> (u8, u8) {
        let prev = self.cur;
        if self.tags.is_some() {
            self.set_tag(cause, prev.1);
        }
        prev
    }
    /// As [`Asm::tag`] with the opcode class too.
    #[inline]
    pub fn tag_class(&mut self, cause: u8, class: u8) -> (u8, u8) {
        let prev = self.cur;
        if self.tags.is_some() {
            self.set_tag(cause, class);
        }
        prev
    }
    /// Back to the (cause, class) [`Asm::tag`] returned.
    #[inline]
    pub fn untag(&mut self, prev: (u8, u8)) {
        if self.tags.is_some() {
            self.set_tag(prev.0, prev.1);
        }
    }
    #[cold]
    fn set_tag(&mut self, cause: u8, class: u8) {
        self.cur = (cause, class);
        let w = self.code.len() as u32;
        let Some(t) = self.tags.as_mut() else { return };
        if let Some(l) = t.last_mut()
            && l.0 == w
        {
            // nothing emitted under the last run: it is replaced (and merged into the one
            // before when they match)
            *l = (w, cause, class);
            let n = t.len();
            if n >= 2 && (t[n - 2].1, t[n - 2].2) == (cause, class) {
                t.pop();
            }
            return;
        }
        if t.last().is_some_and(|l| (l.1, l.2) == (cause, class)) {
            return;
        }
        t.push((w, cause, class));
    }
    /// One word with its own cause (the a64-level tags: FPSR, FPCR, barriers).
    #[inline]
    fn e_tag(&mut self, cause: u8, w: u32) {
        let p = self.tag(cause);
        self.e(w);
        self.untag(p);
    }
    #[inline]
    pub fn e(&mut self, w: u32) {
        self.code.push(w);
    }
    /// Current position in bytes.
    pub fn pos(&self) -> usize {
        self.code.len() * 4
    }
    pub fn patch(&mut self, at: usize, w: u32) {
        self.code[at / 4] = w;
    }

    // ---- moves / immediates ----
    pub fn movz(&mut self, sf: bool, rd: R, imm16: u32, hw: u32) {
        self.e(if sf { 0xD280_0000 } else { 0x5280_0000 }
            | hw << 21
            | (imm16 & 0xffff) << 5
            | zr(rd));
    }
    pub fn movk(&mut self, sf: bool, rd: R, imm16: u32, hw: u32) {
        self.e(if sf { 0xF280_0000 } else { 0x7280_0000 }
            | hw << 21
            | (imm16 & 0xffff) << 5
            | zr(rd));
    }
    pub fn movn(&mut self, sf: bool, rd: R, imm16: u32, hw: u32) {
        self.e(if sf { 0x9280_0000 } else { 0x1280_0000 }
            | hw << 21
            | (imm16 & 0xffff) << 5
            | zr(rd));
    }
    /// Load a 64-bit constant with a fixed sequence (MOVZ + 3 MOVK, 4 words), so the value can be
    /// re-encoded in place ([`set_mov_imm_fixed`]): host addresses relocated when a block moves
    /// to another process (the persistent cache, x86-emulator.md 10.10).
    pub fn mov_imm_fixed(&mut self, rd: R, v: u64) {
        self.movz(true, rd, (v & 0xffff) as u32, 0);
        for k in 1..4 {
            self.movk(true, rd, ((v >> (16 * k)) & 0xffff) as u32, k as u32);
        }
    }
    /// X-reg `rd` = `v` (< 2^48) as a fixed MOVZ + 2 MOVK: a guest address the persistent
    /// cache relocates ([`set_mov_imm_fixed48`]; x86-tso-cache.md). Three words, as
    /// [`Asm::mov_imm`] takes for an address above 4 GiB with no zero half-word.
    pub fn mov_imm_fixed48(&mut self, rd: R, v: u64) {
        debug_assert!(v >> 48 == 0);
        self.movz(true, rd, (v & 0xffff) as u32, 0);
        self.movk(true, rd, ((v >> 16) & 0xffff) as u32, 1);
        self.movk(true, rd, ((v >> 32) & 0xffff) as u32, 2);
    }
    /// Load an arbitrary 64-bit (sf) or 32-bit constant.
    pub fn mov_imm(&mut self, sf: bool, rd: R, v: u64) {
        let v = if sf { v } else { v & 0xffff_ffff };
        let n = if sf { 4 } else { 2 };
        // (a stack array: this runs for most instructions translated, and a Vec cost a malloc
        // and a free each time)
        let all: [u32; 4] = std::array::from_fn(|k| ((v >> (16 * k)) & 0xffff) as u32);
        let halves = &all[..n];
        let zeros = halves.iter().filter(|&&h| h == 0).count();
        let ones = halves.iter().filter(|&&h| h == 0xffff).count();
        if let Some((nb, immr, imms)) = logical_imm(v, if sf { 64 } else { 32 })
            && zeros < n - 1
            && ones < n - 1
        {
            // ORR rd, zr, #imm
            self.e(if sf { 0xB200_0000 } else { 0x3200_0000 }
                | nb << 22
                | immr << 16
                | imms << 10
                | ZR << 5
                | zr(rd));
            return;
        }
        if ones > zeros {
            let mut first = true;
            for (k, &h) in halves.iter().enumerate() {
                if h != 0xffff {
                    if first {
                        self.movn(sf, rd, !h & 0xffff, k as u32);
                        first = false;
                    } else {
                        self.movk(sf, rd, h, k as u32);
                    }
                }
            }
            if first {
                self.movn(sf, rd, 0, 0);
            }
        } else {
            let mut first = true;
            for (k, &h) in halves.iter().enumerate() {
                if h != 0 {
                    if first {
                        self.movz(sf, rd, h, k as u32);
                        first = false;
                    } else {
                        self.movk(sf, rd, h, k as u32);
                    }
                }
            }
            if first {
                self.movz(sf, rd, 0, 0);
            }
        }
    }
    /// MOV rd, rm (ORR rd, zr, rm). 32-bit form zero-extends.
    pub fn mov(&mut self, sf: bool, rd: R, rm: R) {
        self.e(if sf { 0xAA00_03E0 } else { 0x2A00_03E0 } | zr(rm) << 16 | zr(rd));
    }
    /// MOV to/from SP (ADD rd, rn, #0).
    pub fn mov_sp(&mut self, rd: R, rn: R) {
        self.e(0x9100_0000 | sp(rn) << 5 | sp(rd));
    }

    // ---- arithmetic ----
    rrr!(add, 0x8B00_0000, 0x0B00_0000);
    rrr!(adds, 0xAB00_0000, 0x2B00_0000);
    rrr!(sub, 0xCB00_0000, 0x4B00_0000);
    rrr!(subs, 0xEB00_0000, 0x6B00_0000);
    rrr!(and, 0x8A00_0000, 0x0A00_0000);
    rrr!(ands, 0xEA00_0000, 0x6A00_0000);
    rrr!(orr, 0xAA00_0000, 0x2A00_0000);
    rrr!(eor, 0xCA00_0000, 0x4A00_0000);
    rrr!(bic, 0x8A20_0000, 0x0A20_0000);
    rrr!(orn, 0xAA20_0000, 0x2A20_0000);
    rrr!(adc, 0x9A00_0000, 0x1A00_0000);
    rrr!(sbc, 0xDA00_0000, 0x5A00_0000);
    rrr!(adcs, 0xBA00_0000, 0x3A00_0000);
    rrr!(sbcs, 0xFA00_0000, 0x7A00_0000);
    rrr!(lslv, 0x9AC0_2000, 0x1AC0_2000);
    rrr!(lsrv, 0x9AC0_2400, 0x1AC0_2400);
    rrr!(asrv, 0x9AC0_2800, 0x1AC0_2800);
    rrr!(rorv, 0x9AC0_2C00, 0x1AC0_2C00);
    rrr!(udiv, 0x9AC0_0800, 0x1AC0_0800);
    rrr!(sdiv, 0x9AC0_0C00, 0x1AC0_0C00);

    /// ADD rd, rn, rm, LSL #sh
    pub fn add_lsl(&mut self, sf: bool, rd: R, rn: R, rm: R, sh: u32) {
        self.e(if sf { 0x8B00_0000 } else { 0x0B00_0000 }
            | zr(rm) << 16
            | sh << 10
            | zr(rn) << 5
            | zr(rd));
    }
    /// ADD rd, rn, rm, LSR #sh
    pub fn add_lsr(&mut self, sf: bool, rd: R, rn: R, rm: R, sh: u32) {
        self.e(if sf { 0x8B40_0000 } else { 0x0B40_0000 }
            | zr(rm) << 16
            | sh << 10
            | zr(rn) << 5
            | zr(rd));
    }
    /// ORR rd, rn, rm, LSL #sh
    pub fn orr_lsl(&mut self, sf: bool, rd: R, rn: R, rm: R, sh: u32) {
        self.e(if sf { 0xAA00_0000 } else { 0x2A00_0000 }
            | zr(rm) << 16
            | sh << 10
            | zr(rn) << 5
            | zr(rd));
    }
    /// ORR rd, rn, rm, LSR #sh
    pub fn orr_lsr(&mut self, sf: bool, rd: R, rn: R, rm: R, sh: u32) {
        self.e(if sf { 0xAA40_0000 } else { 0x2A40_0000 }
            | zr(rm) << 16
            | sh << 10
            | zr(rn) << 5
            | zr(rd));
    }
    /// EOR rd, rn, rm, LSR #sh
    /// EOR rd, rn, rm, LSL #sh
    pub fn eor_lsl(&mut self, sf: bool, rd: R, rn: R, rm: R, sh: u32) {
        self.e(if sf { 0xCA00_0000 } else { 0x4A00_0000 } | rm << 16 | sh << 10 | rn << 5 | rd);
    }
    pub fn eor_lsr(&mut self, sf: bool, rd: R, rn: R, rm: R, sh: u32) {
        self.e(if sf { 0xCA40_0000 } else { 0x4A40_0000 }
            | zr(rm) << 16
            | sh << 10
            | zr(rn) << 5
            | zr(rd));
    }
    /// SUB rd, rn, rm, LSR #sh
    pub fn sub_lsr(&mut self, sf: bool, rd: R, rn: R, rm: R, sh: u32) {
        self.e(if sf { 0xCB40_0000 } else { 0x4B40_0000 }
            | zr(rm) << 16
            | sh << 10
            | zr(rn) << 5
            | zr(rd));
    }
    /// AND rd, rn, rm, LSR #sh
    pub fn and_lsr(&mut self, sf: bool, rd: R, rn: R, rm: R, sh: u32) {
        self.e(if sf { 0x8A40_0000 } else { 0x0A40_0000 }
            | zr(rm) << 16
            | sh << 10
            | zr(rn) << 5
            | zr(rd));
    }
    /// BIC rd, rn, rm, LSL #sh
    pub fn bic_lsl(&mut self, sf: bool, rd: R, rn: R, rm: R, sh: u32) {
        self.e(if sf { 0x8A20_0000 } else { 0x0A20_0000 }
            | zr(rm) << 16
            | sh << 10
            | zr(rn) << 5
            | zr(rd));
    }
    /// ADD/SUB immediate (12-bit, optionally << 12). `rn`/`rd` may be SP.
    pub fn add_imm(&mut self, sf: bool, rd: R, rn: R, imm: u32) {
        debug_assert!(imm < 4096);
        self.e(if sf { 0x9100_0000 } else { 0x1100_0000 } | imm << 10 | sp(rn) << 5 | sp(rd));
    }
    pub fn sub_imm(&mut self, sf: bool, rd: R, rn: R, imm: u32) {
        debug_assert!(imm < 4096);
        self.e(if sf { 0xD100_0000 } else { 0x5100_0000 } | imm << 10 | sp(rn) << 5 | sp(rd));
    }
    /// ADD rd, rn, #imm, LSL #12
    pub fn add_imm_lsl12(&mut self, sf: bool, rd: R, rn: R, imm: u32) {
        debug_assert!(imm < 4096);
        self.e(if sf { 0x9140_0000 } else { 0x1140_0000 } | imm << 10 | sp(rn) << 5 | sp(rd));
    }
    /// SUB rd, rn, #imm, LSL #12
    pub fn sub_imm_lsl12(&mut self, sf: bool, rd: R, rn: R, imm: u32) {
        debug_assert!(imm < 4096);
        self.e(if sf { 0xD140_0000 } else { 0x5140_0000 } | imm << 10 | sp(rn) << 5 | sp(rd));
    }
    pub fn subs_imm(&mut self, sf: bool, rd: R, rn: R, imm: u32) {
        debug_assert!(imm < 4096);
        self.e(if sf { 0xF100_0000 } else { 0x7100_0000 } | imm << 10 | sp(rn) << 5 | zr(rd));
    }
    pub fn adds_imm(&mut self, sf: bool, rd: R, rn: R, imm: u32) {
        debug_assert!(imm < 4096);
        self.e(if sf { 0xB100_0000 } else { 0x3100_0000 } | imm << 10 | sp(rn) << 5 | zr(rd));
    }
    pub fn cmp(&mut self, sf: bool, rn: R, rm: R) {
        self.subs(sf, ZR, rn, rm);
    }
    pub fn cmn(&mut self, sf: bool, rn: R, rm: R) {
        self.adds(sf, ZR, rn, rm);
    }
    /// `cmp wN, wM, uxtb|uxth` (`bytes` 1 or 2): SUBS (extended register) of the low byte or
    /// halfword of `rm`, zero-extended. `rn` is never 31 (SP in this form).
    pub fn cmp_uxt(&mut self, rn: R, rm: R, bytes: u8) {
        debug_assert!(matches!(bytes, 1 | 2));
        let option = (bytes as u32 - 1) << 13;
        self.e(0x6B20_001F | zr(rm) << 16 | option | sp(rn) << 5);
    }
    pub fn cmp_imm(&mut self, sf: bool, rn: R, imm: u32) {
        self.subs_imm(sf, ZR, rn, imm);
    }
    /// CMP rn, rm, ASR #sh (SUBS shifted register)
    pub fn cmp_asr(&mut self, sf: bool, rn: R, rm: R, sh: u32) {
        debug_assert!(sh < if sf { 64 } else { 32 });
        self.e(if sf { 0xEB80_001F } else { 0x6B80_001F } | zr(rm) << 16 | sh << 10 | zr(rn) << 5);
    }
    /// CCMN rn, #imm, #nzcv, c: the flags of rn + imm when `c` holds, else `nzcv`
    pub fn ccmn_imm(&mut self, sf: bool, rn: R, imm: u32, nzcv: u32, c: Cond) {
        debug_assert!(imm < 32 && nzcv < 16);
        self.e(if sf { 0xBA40_0800 } else { 0x3A40_0800 }
            | imm << 16
            | (c as u32) << 12
            | zr(rn) << 5
            | nzcv);
    }
    /// CCMP rn, rm, #nzcv, c: the flags of rn - rm when `c` holds, else `nzcv`
    pub fn ccmp(&mut self, sf: bool, rn: R, rm: R, nzcv: u32, c: Cond) {
        debug_assert!(nzcv < 16);
        self.e(if sf { 0xFA40_0000 } else { 0x7A40_0000 }
            | zr(rm) << 16
            | (c as u32) << 12
            | zr(rn) << 5
            | nzcv);
    }
    /// Logical op with a bitmask immediate; returns false if not encodable.
    fn logic_imm(&mut self, opc: u32, sf: bool, rd: R, rn: R, imm: u64) -> bool {
        match logical_imm(imm, if sf { 64 } else { 32 }) {
            Some((n, immr, imms)) => {
                self.e(opc
                    | (sf as u32) << 31
                    | n << 22
                    | immr << 16
                    | imms << 10
                    | zr(rn) << 5
                    | if opc == 0x7200_0000 { zr(rd) } else { sp(rd) });
                true
            }
            // (nothing is emitted: callers probe guest immediates with it; a fixed immediate
            // must be checked by its caller, emu-4's TST with 0x101 vanished silently)
            None => false,
        }
    }
    pub fn and_imm(&mut self, sf: bool, rd: R, rn: R, imm: u64) -> bool {
        self.logic_imm(0x1200_0000, sf, rd, rn, imm)
    }
    pub fn orr_imm(&mut self, sf: bool, rd: R, rn: R, imm: u64) -> bool {
        self.logic_imm(0x3200_0000, sf, rd, rn, imm)
    }
    pub fn eor_imm(&mut self, sf: bool, rd: R, rn: R, imm: u64) -> bool {
        self.logic_imm(0x5200_0000, sf, rd, rn, imm)
    }
    pub fn ands_imm(&mut self, sf: bool, rd: R, rn: R, imm: u64) -> bool {
        self.logic_imm(0x7200_0000, sf, rd, rn, imm)
    }
    pub fn tst_imm(&mut self, sf: bool, rn: R, imm: u64) -> bool {
        self.logic_imm(0x7200_0000, sf, ZR, rn, imm)
    }
    pub fn mul(&mut self, sf: bool, rd: R, rn: R, rm: R) {
        self.e(if sf { 0x9B00_7C00 } else { 0x1B00_7C00 } | zr(rm) << 16 | zr(rn) << 5 | zr(rd));
    }
    pub fn smulh(&mut self, rd: R, rn: R, rm: R) {
        self.e(0x9B40_7C00 | zr(rm) << 16 | zr(rn) << 5 | zr(rd));
    }
    pub fn umulh(&mut self, rd: R, rn: R, rm: R) {
        self.e(0x9BC0_7C00 | zr(rm) << 16 | zr(rn) << 5 | zr(rd));
    }
    /// SMULL xd, wn, wm
    pub fn smull(&mut self, rd: R, rn: R, rm: R) {
        self.e(0x9B20_7C00 | zr(rm) << 16 | zr(rn) << 5 | zr(rd));
    }
    /// UMULL xd, wn, wm
    pub fn umull(&mut self, rd: R, rn: R, rm: R) {
        self.e(0x9BA0_7C00 | zr(rm) << 16 | zr(rn) << 5 | zr(rd));
    }
    pub fn rev(&mut self, sf: bool, rd: R, rn: R) {
        self.e(if sf { 0xDAC0_0C00 } else { 0x5AC0_0800 } | zr(rn) << 5 | zr(rd));
    }
    /// REV16: the bytes of each halfword swapped.
    pub fn rev16(&mut self, sf: bool, rd: R, rn: R) {
        self.e(if sf { 0xDAC0_0400 } else { 0x5AC0_0400 } | zr(rn) << 5 | zr(rd));
    }
    /// FCVTZS (`trunc`) / FCVTNS xd, dn|sn: to a signed 64-bit integer, saturating.
    pub fn fcvt_i64(&mut self, trunc: bool, dbl: bool, rd: R, vn: V) {
        let op = match (trunc, dbl) {
            (true, true) => 0x9E78_0000,
            (true, false) => 0x9E38_0000,
            (false, true) => 0x9E60_0000,
            (false, false) => 0x9E20_0000,
        };
        self.e(op | vn << 5 | zr(rd));
    }
    /// As [`Asm::fcvt_i64`] with a 32-bit destination (FCVTZS/FCVTNS wd).
    pub fn fcvt_i32(&mut self, trunc: bool, dbl: bool, rd: R, vn: V) {
        self.fcvt_i64(trunc, dbl, rd, vn);
        let n = self.code.len() - 1;
        self.code[n] &= !0x8000_0000;
    }
    /// LDURSW xt, [xn, #simm9]
    pub fn ldursw(&mut self, rt: R, rn: R, off: i32) {
        self.e(0xB880_0000 | ((off as u32) & 0x1ff) << 12 | sp(rn) << 5 | zr(rt));
    }
    /// LDR xt, [xn], #imm (post-index)
    pub fn ldr_post(&mut self, rt: R, rn: R, off: i32) {
        self.e(0xF840_0400 | ((off as u32) & 0x1ff) << 12 | sp(rn) << 5 | zr(rt));
    }
    /// DMB ISHST (store-store barrier)
    pub fn dmb_ishst(&mut self) {
        self.e_tag(cause::TSO, 0xD503_3ABF);
    }
    /// CMN xn, #1 (flags of xn + 1: Z when xn == -1)
    pub fn cmn_imm1(&mut self, rn: R) {
        self.e(0xB100_0400 | sp(rn) << 5 | 31);
    }
    /// MSUB rd = ra - rn * rm
    pub fn msub(&mut self, sf: bool, rd: R, rn: R, rm: R, ra: R) {
        self.e(if sf { 0x9B00_8000 } else { 0x1B00_8000 }
            | zr(rm) << 16
            | zr(ra) << 10
            | zr(rn) << 5
            | zr(rd));
    }
    /// CMLT vd.16b, vn.16b, #0 (0xff where the byte is negative)
    pub fn cmlt0_16b(&mut self, vd: V, vn: V) {
        self.e(0x4E20_A800 | vn << 5 | vd);
    }
    /// ADDV hd, vn.8h
    pub fn addv_h(&mut self, vd: V, vn: V) {
        self.e(0x4E71_B800 | vn << 5 | vd);
    }
    /// UMOV wd, vn.h[0]
    /// UMOV wd, vn.h[idx]
    pub fn umov_h(&mut self, rd: R, vn: V, idx: u32) {
        self.e(0x0E00_3C00 | ((idx & 7) << 2 | 2) << 16 | vn << 5 | zr(rd));
    }
    /// INS vd.h[idx], wn
    pub fn ins_h_gpr(&mut self, vd: V, idx: u32, rn: R) {
        self.e(0x4E00_1C00 | ((idx & 7) << 2 | 2) << 16 | zr(rn) << 5 | vd);
    }
    /// SQXTN{2} (signed saturating narrow; `size` of the narrow lanes: 0 = 8-bit, 1 = 16-bit),
    /// `upper`: the upper half of vd (keeping the lower)
    pub fn sqxtn(&mut self, size: u32, upper: bool, vd: V, vn: V) {
        self.e(0x0E21_4800 | (upper as u32) << 30 | size << 22 | vn << 5 | vd);
    }
    /// SQXTUN{2} (signed to unsigned saturating narrow)
    pub fn sqxtun(&mut self, size: u32, upper: bool, vd: V, vn: V) {
        self.e(0x2E21_2800 | (upper as u32) << 30 | size << 22 | vn << 5 | vd);
    }
    /// XTN vd.2s, vn.2d (the low 32 bits of each 64-bit lane)
    pub fn xtn_2s(&mut self, vd: V, vn: V) {
        self.e(0x0EA1_2800 | vn << 5 | vd);
    }
    /// UMULL vd.2d, vn.2s, vm.2s
    pub fn umull_2d(&mut self, vd: V, vn: V, vm: V) {
        self.e(0x2EA0_C000 | vm << 16 | vn << 5 | vd);
    }
    /// PMULL vd.1q, vn.1d, vm.1d (`upper`: PMULL2 vd.1q, vn.2d, vm.2d, the high doublewords):
    /// the 128-bit carry-less product (FEAT_PMULL: [`super::has_pmull`]).
    pub fn pmull_1q(&mut self, upper: bool, vd: V, vn: V, vm: V) {
        self.e(0x0EE0_E000 | (upper as u32) << 30 | vm << 16 | vn << 5 | vd);
    }
    /// SMULL/UMULL{2} (`upper`: the high halves) of lanes of `size` (0 = 8-bit, 1 = 16-bit,
    /// 2 = 32-bit) into lanes twice as wide.
    pub fn mull(&mut self, signed: bool, upper: bool, size: u32, vd: V, vn: V, vm: V) {
        self.e(0x0E20_C000
            | (upper as u32) << 30
            | (!signed as u32) << 29
            | size << 22
            | vm << 16
            | vn << 5
            | vd);
    }
    /// SXTL/UXTL (SSHLL/USHLL #0): the low lanes of `from` size (0 = 8-bit, 1 = 16-bit,
    /// 2 = 32-bit) widened to twice their size.
    pub fn xtl(&mut self, signed: bool, from: u32, vd: V, vn: V) {
        self.e(0x0F00_A400 | (!signed as u32) << 29 | 0x8_0000 << from | vn << 5 | vd);
    }
    /// SXTL2/UXTL2 (`signed`): the upper half's lanes of `from` (0 B, 1 H, 2 S) widened.
    pub fn xtl2(&mut self, signed: bool, from: u32, vd: V, vn: V) {
        self.e(0x4F00_A400 | (!signed as u32) << 29 | 0x8_0000 << from | vn << 5 | vd);
    }
    /// SADDLP/UADDLP vd, vn (Q = 1): adjacent pairs of `size` (0 B, 1 H, 2 S) lanes added
    /// into lanes twice as wide.
    pub fn addlp(&mut self, signed: bool, size: u32, vd: V, vn: V) {
        self.e(0x4E20_2800 | (!signed as u32) << 29 | size << 22 | vn << 5 | vd);
    }
    /// SABD/UABD vd, vn, vm (Q = 1): lane-wise absolute differences of `size` lanes.
    pub fn abd(&mut self, signed: bool, size: u32, vd: V, vn: V, vm: V) {
        self.e(0x4E20_7400 | (!signed as u32) << 29 | size << 22 | vm << 16 | vn << 5 | vd);
    }
    /// MUL vd, vn, vm (Q = 1) on `size` (0 B, 1 H, 2 S) lanes.
    pub fn mul_v(&mut self, size: u32, vd: V, vn: V, vm: V) {
        self.e(0x4E20_9C00 | size << 22 | vm << 16 | vn << 5 | vd);
    }
    /// FRINTX dd/sd (scalar) or vd.2d/4s (`vector`): rounded by FPCR's mode (nearest in
    /// generated code), IXC when inexact.
    pub fn frintx(&mut self, dbl: bool, vector: bool, vd: V, vn: V) {
        let w = if vector {
            0x6E21_9800 | (dbl as u32) << 22
        } else {
            0x1E27_4000 | (dbl as u32) << 22
        };
        self.e(w | vn << 5 | vd);
    }
    /// UMOV wd/xd, vn.<esize>[idx] (`esize` bytes: 1, 2, 4 or 8; zero-extended).
    pub fn umov(&mut self, esize: u8, rd: R, vn: V, idx: u32) {
        let (q, imm5) = match esize {
            1 => (0, (idx & 15) << 1 | 1),
            2 => (0, (idx & 7) << 2 | 2),
            4 => (0, (idx & 3) << 3 | 4),
            _ => (1, (idx & 1) << 4 | 8),
        };
        self.e(0x0E00_3C00 | q << 30 | imm5 << 16 | vn << 5 | zr(rd));
    }
    /// INS vd.<esize>[idx], wn/xn (`esize` bytes: 1, 2, 4 or 8).
    pub fn ins_gpr(&mut self, esize: u8, vd: V, idx: u32, rn: R) {
        let imm5 = match esize {
            1 => (idx & 15) << 1 | 1,
            2 => (idx & 7) << 2 | 2,
            4 => (idx & 3) << 3 | 4,
            _ => (idx & 1) << 4 | 8,
        };
        self.e(0x4E00_1C00 | imm5 << 16 | zr(rn) << 5 | vd);
    }
    /// FCVTL2 vd.2d, vn.4s (the high two singles widened).
    pub fn fcvtl2_2d(&mut self, vd: V, vn: V) {
        self.e(0x4E61_7800 | vn << 5 | vd);
    }
    /// FRINT32Z/FRINT32X/FRINT64Z/FRINT64X (FEAT_FRINTTS; `x`: FPCR's rounding, else toward
    /// zero), scalar or `vector` (.4s/.2d): NaN and out-of-range values give -2^31 / -2^63 with
    /// IOC, an inexact one in range IXC
    pub fn frint_ts(&mut self, bits64: bool, x: bool, dbl: bool, vector: bool, vd: V, vn: V) {
        let (b64, x, d) = (bits64 as u32, x as u32, dbl as u32);
        self.e(if vector {
            0x4E21_E800 | x << 29 | d << 22 | b64 << 12
        } else {
            0x1E28_4000 | d << 22 | b64 << 16 | x << 15
        } | vn << 5
            | vd);
    }
    /// FCVTZS vd.2d, vn.2d
    pub fn fcvtzs_2d(&mut self, vd: V, vn: V) {
        self.e(0x4EE1_B800 | vn << 5 | vd);
    }
    /// REV64 vd.4s, vn.4s: the two words of each doubleword swapped
    pub fn rev64_4s(&mut self, vd: V, vn: V) {
        self.e(0x4EA0_0800 | vn << 5 | vd);
    }
    /// UZP1/TRN1/ZIP1/UZP2/TRN2/ZIP2 vd, vn, vm (Q=1; lanes of `sz`: 2 = S, 3 = D)
    pub fn perm(&mut self, p: Perm, sz: u32, vd: V, vn: V, vm: V) {
        self.e(0x4E00_0800 | sz << 22 | vm << 16 | (p as u32) << 12 | vn << 5 | vd);
    }
    /// USRA vd.2d, vn.2d, #sh (1..=64): vd += vn >> sh
    pub fn usra_2d(&mut self, vd: V, vn: V, sh: u32) {
        self.e(0x6F00_1400 | (128 - sh) << 16 | vn << 5 | vd);
    }
    /// SHRN vd.2s, vn.2d, #sh (1..=32; the upper half of vd zeroed)
    pub fn shrn_2s(&mut self, vd: V, vn: V, sh: u32) {
        self.e(0x0F00_8400 | (64 - sh) << 16 | vn << 5 | vd);
    }
    /// SHRN2 vd.4s (upper half), vn.2d, #sh (1..=32)
    pub fn shrn2_4s(&mut self, vd: V, vn: V, sh: u32) {
        self.e(0x4F00_8400 | (64 - sh) << 16 | vn << 5 | vd);
    }
    /// FRECPE vd.2d, vn.2d (8 fraction bits while FPCR.AH = 0)
    pub fn frecpe_2d(&mut self, vd: V, vn: V) {
        self.e(0x4EE1_D800 | vn << 5 | vd);
    }
    /// FRSQRTE vd.2d, vn.2d (8 fraction bits while FPCR.AH = 0)
    pub fn frsqrte_2d(&mut self, vd: V, vn: V) {
        self.e(0x6EE1_D800 | vn << 5 | vd);
    }
    /// FRECPS vd.2d, vn.2d, vm.2d: 2 - vn * vm, fused
    pub fn frecps_2d(&mut self, vd: V, vn: V, vm: V) {
        self.e(0x4E60_FC00 | vm << 16 | vn << 5 | vd);
    }
    /// FRSQRTS vd.2d, vn.2d, vm.2d: (3 - vn * vm) / 2, fused
    pub fn frsqrts_2d(&mut self, vd: V, vn: V, vm: V) {
        self.e(0x4EE0_FC00 | vm << 16 | vn << 5 | vd);
    }
    /// CRC32CB/CH/CW wd, wn, wm / CRC32CX wd, wn, xm (`size` bytes of rm: 1, 2, 4 or 8).
    pub fn crc32c(&mut self, size: u8, rd: R, rn: R, rm: R) {
        let (sf, sz) = match size {
            1 => (0, 0),
            2 => (0, 1),
            4 => (0, 2),
            _ => (1, 3),
        };
        self.e(0x1AC0_5000 | sf << 31 | zr(rm) << 16 | sz << 10 | zr(rn) << 5 | zr(rd));
    }
    /// NEG vd, vn (lanes of `sz`: 0 = B, 1 = H, 2 = S, 3 = D; wrapping).
    pub fn neg_v(&mut self, sz: u32, vd: V, vn: V) {
        self.e(0x6E20_B800 | sz << 22 | vn << 5 | vd);
    }
    /// ABS vd, vn (lanes of `sz`: 0 = B, 1 = H, 2 = S; the most negative value stays itself).
    pub fn abs_v(&mut self, sz: u32, vd: V, vn: V) {
        self.e(0x4E20_B800 | sz << 22 | vn << 5 | vd);
    }
    /// RSHRN{2} vd.4H/8H, vn.4S, #shift (1..=16): each 32-bit lane plus 2^(shift-1), shifted
    /// right and truncated to 16 bits (`upper`: into the upper half, the lower kept).
    pub fn rshrn_h(&mut self, upper: bool, vd: V, vn: V, shift: u32) {
        self.e(0x0F00_8C00 | (upper as u32) << 30 | (32 - shift) << 16 | vn << 5 | vd);
    }
    /// SHRN vd.4H, vn.4S, #shift (1..=16): each 32-bit lane shifted right and truncated to 16
    /// bits (the upper half of vd zeroed).
    pub fn shrn_h(&mut self, vd: V, vn: V, shift: u32) {
        self.e(0x0F00_8400 | (32 - shift) << 16 | vn << 5 | vd);
    }
    /// XTN vd.8B/4H/2S, vn.8H/4S/2D (`size` of the narrow lanes: 0 = B, 1 = H, 2 = S): each lane's
    /// low half (the upper half of vd zeroed).
    pub fn xtn(&mut self, size: u32, vd: V, vn: V) {
        self.e(0x0E21_2800 | size << 22 | vn << 5 | vd);
    }
    /// UADDLV hd, vn.8B: the sum of the low eight bytes (the rest of vd zeroed).
    pub fn uaddlv_8b(&mut self, vd: V, vn: V) {
        self.e(0x2E30_3800 | vn << 5 | vd);
    }
    /// UMINV hd, vn.8H: the smallest unsigned halfword (the rest of vd zeroed).
    pub fn uminv_h(&mut self, vd: V, vn: V) {
        self.e(0x6E71_A800 | vn << 5 | vd);
    }
    /// MOVI vd.2D, #mask: byte k of each doubleword 0xff when bit k of `imm8` is set, else 0.
    pub fn movi_mask_2d(&mut self, vd: V, imm8: u32) {
        self.e(0x6F00_E400 | (imm8 >> 5 & 7) << 16 | (imm8 & 31) << 5 | vd);
    }
    /// FADDP sd/dd, vn.2S/2D: the sum of lanes 0 and 1 (scalar pairwise add).
    pub fn faddp_s(&mut self, dbl: bool, vd: V, vn: V) {
        self.e(0x7E30_D800 | (dbl as u32) << 22 | vn << 5 | vd);
    }
    /// FADDP vd, vn, vm (4S or 2D: pairwise sums of vn's lanes, then vm's).
    pub fn faddp_v(&mut self, dbl: bool, vd: V, vn: V, vm: V) {
        self.e(0x6E20_D400 | (dbl as u32) << 22 | vm << 16 | vn << 5 | vd);
    }
    pub fn umov_h0(&mut self, rd: R, vn: V) {
        self.e(0x0E02_3C00 | vn << 5 | zr(rd));
    }
    pub fn clz(&mut self, sf: bool, rd: R, rn: R) {
        self.e(if sf { 0xDAC0_1000 } else { 0x5AC0_1000 } | zr(rn) << 5 | zr(rd));
    }
    pub fn rbit(&mut self, sf: bool, rd: R, rn: R) {
        self.e(if sf { 0xDAC0_0000 } else { 0x5AC0_0000 } | zr(rn) << 5 | zr(rd));
    }

    // ---- bitfield ----
    pub fn ubfm(&mut self, sf: bool, rd: R, rn: R, immr: u32, imms: u32) {
        self.e(if sf { 0xD340_0000 } else { 0x5300_0000 }
            | immr << 16
            | imms << 10
            | zr(rn) << 5
            | zr(rd));
    }
    pub fn sbfm(&mut self, sf: bool, rd: R, rn: R, immr: u32, imms: u32) {
        self.e(if sf { 0x9340_0000 } else { 0x1300_0000 }
            | immr << 16
            | imms << 10
            | zr(rn) << 5
            | zr(rd));
    }
    pub fn bfm(&mut self, sf: bool, rd: R, rn: R, immr: u32, imms: u32) {
        self.e(if sf { 0xB340_0000 } else { 0x3300_0000 }
            | immr << 16
            | imms << 10
            | zr(rn) << 5
            | zr(rd));
    }
    pub fn lsl_imm(&mut self, sf: bool, rd: R, rn: R, sh: u32) {
        let w = if sf { 64 } else { 32 };
        self.ubfm(sf, rd, rn, (w - sh) % w, w - 1 - sh);
    }
    pub fn lsr_imm(&mut self, sf: bool, rd: R, rn: R, sh: u32) {
        self.ubfm(sf, rd, rn, sh, if sf { 63 } else { 31 });
    }
    pub fn asr_imm(&mut self, sf: bool, rd: R, rn: R, sh: u32) {
        self.sbfm(sf, rd, rn, sh, if sf { 63 } else { 31 });
    }
    pub fn ubfx(&mut self, sf: bool, rd: R, rn: R, lsb: u32, width: u32) {
        self.ubfm(sf, rd, rn, lsb, lsb + width - 1);
    }
    pub fn sbfx(&mut self, sf: bool, rd: R, rn: R, lsb: u32, width: u32) {
        self.sbfm(sf, rd, rn, lsb, lsb + width - 1);
    }
    /// BFI rd, rn, #lsb, #width
    pub fn bfi(&mut self, sf: bool, rd: R, rn: R, lsb: u32, width: u32) {
        let w = if sf { 64 } else { 32 };
        self.bfm(sf, rd, rn, (w - lsb) % w, width - 1);
    }
    /// Zero-extend the low `bytes` (1, 2, 4) of rn into rd.
    pub fn uxt(&mut self, rd: R, rn: R, bytes: u8) {
        match bytes {
            1 => self.ubfm(false, rd, rn, 0, 7),
            2 => self.ubfm(false, rd, rn, 0, 15),
            4 => self.mov(false, rd, rn),
            _ => {
                if rd != rn {
                    self.mov(true, rd, rn)
                }
            }
        }
    }
    /// Sign-extend the low `bytes` (1, 2, 4) of rn into the 64-bit rd.
    pub fn sxt(&mut self, rd: R, rn: R, bytes: u8) {
        match bytes {
            1 => self.sbfm(true, rd, rn, 0, 7),
            2 => self.sbfm(true, rd, rn, 0, 15),
            4 => self.sbfm(true, rd, rn, 0, 31),
            _ => {
                if rd != rn {
                    self.mov(true, rd, rn)
                }
            }
        }
    }
    /// EXTR (ROR by immediate when rn == rm).
    pub fn extr(&mut self, sf: bool, rd: R, rn: R, rm: R, lsb: u32) {
        self.e(if sf { 0x93C0_0000 } else { 0x1380_0000 }
            | zr(rm) << 16
            | lsb << 10
            | zr(rn) << 5
            | zr(rd));
    }

    // ---- conditional ----
    pub fn csel(&mut self, sf: bool, rd: R, rn: R, rm: R, c: Cond) {
        self.e(if sf { 0x9A80_0000 } else { 0x1A80_0000 }
            | zr(rm) << 16
            | (c as u32) << 12
            | zr(rn) << 5
            | zr(rd));
    }
    /// CSINC: rd = c ? rn : rm + 1.
    pub fn csinc(&mut self, sf: bool, rd: R, rn: R, rm: R, c: Cond) {
        self.e(if sf { 0x9A80_0400 } else { 0x1A80_0400 }
            | zr(rm) << 16
            | (c as u32) << 12
            | zr(rn) << 5
            | zr(rd));
    }
    pub fn cset(&mut self, sf: bool, rd: R, c: Cond) {
        // CSINC rd, zr, zr, invert(c)
        self.e(if sf { 0x9A80_0400 } else { 0x1A80_0400 }
            | ZR << 16
            | (c.invert() as u32) << 12
            | ZR << 5
            | zr(rd));
    }
    /// CINC rd, rn, c (CSINC rd, rn, rn, invert(c)).
    pub fn cinc(&mut self, sf: bool, rd: R, rn: R, c: Cond) {
        self.e(if sf { 0x9A80_0400 } else { 0x1A80_0400 }
            | zr(rn) << 16
            | (c.invert() as u32) << 12
            | zr(rn) << 5
            | zr(rd));
    }
    pub fn mrs_fpsr(&mut self, rt: R) {
        self.e_tag(cause::FPSR, 0xD53B_4420 | zr(rt));
    }
    pub fn msr_fpsr(&mut self, rt: R) {
        self.e_tag(cause::FPSR, 0xD51B_4420 | zr(rt));
    }
    /// MRS Xt, FPCR
    pub fn mrs_fpcr(&mut self, rt: R) {
        self.e_tag(cause::FPCR, 0xD53B_4400 | zr(rt));
    }
    /// MSR FPCR, Xt (31: XZR)
    pub fn msr_fpcr(&mut self, rt: R) {
        self.e_tag(cause::FPCR, 0xD51B_4400 | zr(rt));
    }
    /// MRS Xt, AFPCR (Apple's s3_6_c15_c2_5: compatibility-mode threads only, jit::fpcr_stub)
    pub fn mrs_afpcr(&mut self, rt: R) {
        self.e_tag(cause::FPCR, 0xD53E_F2A0 | zr(rt));
    }
    /// MSR AFPCR, Xt (31: XZR)
    pub fn msr_afpcr(&mut self, rt: R) {
        self.e_tag(cause::FPCR, 0xD51E_F2A0 | zr(rt));
    }
    pub fn mrs_nzcv(&mut self, rt: R) {
        self.e(0xD53B_4200 | zr(rt));
    }
    pub fn msr_nzcv(&mut self, rt: R) {
        self.e(0xD51B_4200 | zr(rt));
    }
    /// CFINV (FEAT_FlagM): C = NOT C.
    pub fn cfinv(&mut self) {
        self.e(0xD500_401F);
    }
    /// RMIF Xn, #shift, #mask (FEAT_FlagM): Xn rotated right by `shift`, its low four bits
    /// into the NZCV flags `mask` selects (8 = N, 4 = Z, 2 = C, 1 = V).
    pub fn rmif(&mut self, rn: R, shift: u32, mask: u32) {
        debug_assert!(shift < 64 && mask < 16);
        self.e(0xBA00_0400 | shift << 15 | zr(rn) << 5 | mask);
    }

    // ---- loads / stores (integer) ----
    /// LDR/STR with an unsigned scaled 12-bit offset. `size` in bytes (1, 2, 4, 8).
    pub fn ldr_uoff(&mut self, size: u8, rt: R, rn: R, off: u32) {
        let (op, sh) = match size {
            1 => (0x3940_0000, 0),
            2 => (0x7940_0000, 1),
            4 => (0xB940_0000, 2),
            _ => (0xF940_0000, 3),
        };
        debug_assert!(off.is_multiple_of(1 << sh) && (off >> sh) < 4096);
        self.e(op | (off >> sh) << 10 | sp(rn) << 5 | zr(rt));
    }
    pub fn str_uoff(&mut self, size: u8, rt: R, rn: R, off: u32) {
        let (op, sh) = match size {
            1 => (0x3900_0000, 0),
            2 => (0x7900_0000, 1),
            4 => (0xB900_0000, 2),
            _ => (0xF900_0000, 3),
        };
        debug_assert!(off.is_multiple_of(1 << sh) && (off >> sh) < 4096);
        self.e(op | (off >> sh) << 10 | sp(rn) << 5 | zr(rt));
    }
    /// LDUR (unscaled signed 9-bit offset), zero-extending.
    pub fn ldur(&mut self, size: u8, rt: R, rn: R, off: i32) {
        let op = match size {
            1 => 0x3840_0000,
            2 => 0x7840_0000,
            4 => 0xB840_0000,
            _ => 0xF840_0000,
        };
        self.e(op | ((off as u32) & 0x1ff) << 12 | sp(rn) << 5 | zr(rt));
    }
    /// LDR of `size` bytes, post-index: `rt = [rn]; rn += off` (zero-extended; `off` in
    /// -256..256). A faulting load leaves `rn` as it was.
    pub fn ldr_post_sized(&mut self, size: u8, rt: R, rn: R, off: i32) {
        self.ldur(size, rt, rn, off);
        if let Some(w) = self.code.last_mut() {
            *w |= 0x400;
        }
    }
    /// STR of `size` bytes, pre-index: `rn += off; [rn] = rt` (`off` in -256..256). A faulting
    /// store leaves `rn` as it was.
    pub fn str_pre_sized(&mut self, size: u8, rt: R, rn: R, off: i32) {
        self.stur(size, rt, rn, off);
        if let Some(w) = self.code.last_mut() {
            *w |= 0xC00;
        }
    }
    pub fn stur(&mut self, size: u8, rt: R, rn: R, off: i32) {
        let op = match size {
            1 => 0x3800_0000,
            2 => 0x7800_0000,
            4 => 0xB800_0000,
            _ => 0xF800_0000,
        };
        self.e(op | ((off as u32) & 0x1ff) << 12 | sp(rn) << 5 | zr(rt));
    }
    /// LDAPUR / STLUR (FEAT_LRCPC2): RCpc acquire load / release store with simm9.
    pub fn ldapur(&mut self, size: u8, rt: R, rn: R, off: i32) {
        let op = match size {
            1 => 0x1940_0000,
            2 => 0x5940_0000,
            4 => 0x9940_0000,
            _ => 0xD940_0000,
        };
        self.e(op | ((off as u32) & 0x1ff) << 12 | sp(rn) << 5 | zr(rt));
    }
    pub fn stlur(&mut self, size: u8, rt: R, rn: R, off: i32) {
        let op = match size {
            1 => 0x1900_0000,
            2 => 0x5900_0000,
            4 => 0x9900_0000,
            _ => 0xD900_0000,
        };
        self.e(op | ((off as u32) & 0x1ff) << 12 | sp(rn) << 5 | zr(rt));
    }
    /// LDAR / STLR (no offset).
    pub fn ldar(&mut self, size: u8, rt: R, rn: R) {
        let op = match size {
            1 => 0x08DF_FC00,
            2 => 0x48DF_FC00,
            4 => 0x88DF_FC00,
            _ => 0xC8DF_FC00,
        };
        self.e(op | sp(rn) << 5 | zr(rt));
    }
    pub fn stlr(&mut self, size: u8, rt: R, rn: R) {
        let op = match size {
            1 => 0x089F_FC00,
            2 => 0x489F_FC00,
            4 => 0x889F_FC00,
            _ => 0xC89F_FC00,
        };
        self.e(op | sp(rn) << 5 | zr(rt));
    }
    /// CASAL{B,H} (LSE): compare Rs with [Xn], store Rt there if equal; Rs = the old value.
    /// Acquire + release: a locked x86 CMPXCHG.
    pub fn casal(&mut self, size: u8, rs: R, rt: R, rn: R) {
        self.e(0x08E0_FC00 | lse_size(size) << 30 | zr(rs) << 16 | sp(rn) << 5 | zr(rt));
    }
    /// CASPAL xs, xs+1, xt, xt+1, [xn] (LSE, 64-bit pairs): compare the pair Rs:Rs+1 (low
    /// doubleword first) with the 16 bytes at [Xn], store Rt:Rt+1 there if equal; the pair Rs
    /// receives the old value. `rs` and `rt` must be even. Acquire + release: a locked x86
    /// CMPXCHG16B. [Xn] must be 16-byte aligned (else an alignment fault).
    pub fn caspal(&mut self, rs: R, rt: R, rn: R) {
        debug_assert!(rs & 1 == 0 && rt & 1 == 0 && rs < 30 && rt < 30);
        self.e(0x4860_FC00 | zr(rs) << 16 | sp(rn) << 5 | zr(rt));
    }
    /// LD<op>AL{B,H} (LSE): Rt = old [Xn], [Xn] = old <op> Rs; op 0 ADD, 1 CLR (and-not),
    /// 2 EOR, 3 SET (or). Acquire + release.
    pub fn ldopal(&mut self, size: u8, op: u32, rs: R, rt: R, rn: R) {
        self.e(0x38E0_0000
            | lse_size(size) << 30
            | zr(rs) << 16
            | (op & 3) << 12
            | sp(rn) << 5
            | zr(rt));
    }
    /// SWPAL{B,H} (LSE): Rt = old [Xn], [Xn] = Rs. Acquire + release.
    pub fn swpal(&mut self, size: u8, rs: R, rt: R, rn: R) {
        self.e(0x38E0_8000 | lse_size(size) << 30 | zr(rs) << 16 | sp(rn) << 5 | zr(rt));
    }
    /// STP/LDP of 64-bit registers, signed offset (multiple of 8).
    pub fn stp(&mut self, rt: R, rt2: R, rn: R, off: i32) {
        self.e(0xA900_0000
            | (((off / 8) as u32) & 0x7f) << 15
            | zr(rt2) << 10
            | sp(rn) << 5
            | zr(rt));
    }
    pub fn ldp(&mut self, rt: R, rt2: R, rn: R, off: i32) {
        self.e(0xA940_0000
            | (((off / 8) as u32) & 0x7f) << 15
            | zr(rt2) << 10
            | sp(rn) << 5
            | zr(rt));
    }
    /// STP pre-index (push) / LDP post-index (pop).
    pub fn stp_pre(&mut self, rt: R, rt2: R, rn: R, off: i32) {
        self.e(0xA980_0000
            | (((off / 8) as u32) & 0x7f) << 15
            | zr(rt2) << 10
            | sp(rn) << 5
            | zr(rt));
    }
    pub fn ldp_post(&mut self, rt: R, rt2: R, rn: R, off: i32) {
        self.e(0xA8C0_0000
            | (((off / 8) as u32) & 0x7f) << 15
            | zr(rt2) << 10
            | sp(rn) << 5
            | zr(rt));
    }

    /// LDR/STR (register offset): `[rn, rm{, lsl #log2(size)}]`.
    pub fn ldr_reg(&mut self, size: u8, rt: R, rn: R, rm: R, shift: bool) {
        let op = match size {
            1 => 0x3860_6800,
            2 => 0x7860_6800,
            4 => 0xB860_6800,
            _ => 0xF860_6800,
        };
        self.e(op | zr(rm) << 16 | (shift as u32) << 12 | sp(rn) << 5 | zr(rt));
    }
    pub fn str_reg(&mut self, size: u8, rt: R, rn: R, rm: R, shift: bool) {
        let op = match size {
            1 => 0x3820_6800,
            2 => 0x7820_6800,
            4 => 0xB820_6800,
            _ => 0xF820_6800,
        };
        self.e(op | zr(rm) << 16 | (shift as u32) << 12 | sp(rn) << 5 | zr(rt));
    }
    /// SIMD LDR/STR (register offset) of q/d/s.
    pub fn vldr_reg(&mut self, size: u8, vt: V, rn: R, rm: R, shift: bool) {
        let op = match size {
            16 => 0x3CE0_6800,
            8 => 0xFC60_6800,
            _ => 0xBC60_6800,
        };
        self.e(op | zr(rm) << 16 | (shift as u32) << 12 | sp(rn) << 5 | vt);
    }
    pub fn vstr_reg(&mut self, size: u8, vt: V, rn: R, rm: R, shift: bool) {
        let op = match size {
            16 => 0x3CA0_6800,
            8 => 0xFC20_6800,
            _ => 0xBC20_6800,
        };
        self.e(op | zr(rm) << 16 | (shift as u32) << 12 | sp(rn) << 5 | vt);
    }

    // ---- SIMD loads / stores ----
    /// LDR q/d/s with an unsigned scaled offset (size 16, 8, 4).
    pub fn vldr(&mut self, size: u8, vt: V, rn: R, off: u32) {
        let (op, sh) = match size {
            16 => (0x3DC0_0000, 4),
            8 => (0xFD40_0000, 3),
            _ => (0xBD40_0000, 2),
        };
        self.e(op | (off >> sh) << 10 | sp(rn) << 5 | vt);
    }
    pub fn vstr(&mut self, size: u8, vt: V, rn: R, off: u32) {
        let (op, sh) = match size {
            16 => (0x3D80_0000, 4),
            8 => (0xFD00_0000, 3),
            _ => (0xBD00_0000, 2),
        };
        self.e(op | (off >> sh) << 10 | sp(rn) << 5 | vt);
    }
    /// LDUR/STUR q/d/s (simm9).
    pub fn vldur(&mut self, size: u8, vt: V, rn: R, off: i32) {
        let op = match size {
            16 => 0x3CC0_0000,
            8 => 0xFC40_0000,
            _ => 0xBC40_0000,
        };
        self.e(op | ((off as u32) & 0x1ff) << 12 | sp(rn) << 5 | vt);
    }
    pub fn vstur(&mut self, size: u8, vt: V, rn: R, off: i32) {
        let op = match size {
            16 => 0x3C80_0000,
            8 => 0xFC00_0000,
            _ => 0xBC00_0000,
        };
        self.e(op | ((off as u32) & 0x1ff) << 12 | sp(rn) << 5 | vt);
    }
    pub fn stp_q(&mut self, vt: V, vt2: V, rn: R, off: i32) {
        self.e(0xAD00_0000 | (((off / 16) as u32) & 0x7f) << 15 | vt2 << 10 | sp(rn) << 5 | vt);
    }
    pub fn ldp_q(&mut self, vt: V, vt2: V, rn: R, off: i32) {
        self.e(0xAD40_0000 | (((off / 16) as u32) & 0x7f) << 15 | vt2 << 10 | sp(rn) << 5 | vt);
    }
    /// STP/LDP q post-index: `[rn], #off` (a multiple of 16).
    pub fn stp_q_post(&mut self, vt: V, vt2: V, rn: R, off: i32) {
        self.e(0xAC80_0000 | (((off / 16) as u32) & 0x7f) << 15 | vt2 << 10 | sp(rn) << 5 | vt);
    }
    pub fn ldp_q_post(&mut self, vt: V, vt2: V, rn: R, off: i32) {
        self.e(0xACC0_0000 | (((off / 16) as u32) & 0x7f) << 15 | vt2 << 10 | sp(rn) << 5 | vt);
    }
    pub fn stp_d(&mut self, vt: V, vt2: V, rn: R, off: i32) {
        self.e(0x6D00_0000 | (((off / 8) as u32) & 0x7f) << 15 | vt2 << 10 | sp(rn) << 5 | vt);
    }
    pub fn ldp_d(&mut self, vt: V, vt2: V, rn: R, off: i32) {
        self.e(0x6D40_0000 | (((off / 8) as u32) & 0x7f) << 15 | vt2 << 10 | sp(rn) << 5 | vt);
    }

    // ---- barriers ----
    pub fn dmb_ish(&mut self) {
        self.e_tag(cause::TSO, 0xD503_3BBF);
    }
    pub fn dmb_ishld(&mut self) {
        self.e_tag(cause::TSO, 0xD503_39BF);
    }
    /// PRFUM <prfop>, [xn, #off] (off in -256..=255; prfop: 0 PLDL1KEEP, 1 PLDL1STRM,
    /// 2 PLDL2KEEP, 4 PLDL3KEEP, 16 PSTL1KEEP).
    pub fn prfum(&mut self, prfop: u32, rn: R, off: i32) {
        debug_assert!((-256..=255).contains(&off) && prfop < 32);
        self.e(0xF880_0000 | ((off as u32) & 0x1ff) << 12 | sp(rn) << 5 | prfop);
    }
    pub fn dsb_ish(&mut self) {
        self.e_tag(cause::TSO, 0xD503_3B9F);
    }

    // ---- branches ----
    pub fn b(&mut self, from: usize, to: usize) {
        self.e(b_word(from, to));
    }
    pub fn bl_rel(&mut self, delta_bytes: i64) {
        self.e(0x9400_0000 | ((delta_bytes >> 2) as u32 & 0x03ff_ffff));
    }
    /// B.cond with a placeholder; returns its position for [`Asm::fix_bcond`].
    pub fn bcond_fwd(&mut self, c: Cond) -> usize {
        let p = self.pos();
        self.e(0x5400_0000 | c as u32);
        p
    }
    /// B.NV (always taken, as B.AL) with a placeholder for [`Asm::fix_bcond`]: the split-lock
    /// fast path's jump over its helper path (`Config::lock_faultsplit`), the one word that
    /// marks it for `fault::try_lock_split`.
    pub fn b_nv_fwd(&mut self) -> usize {
        let p = self.pos();
        self.e(0x5400_000f);
        p
    }
    pub fn fix_bcond(&mut self, at: usize, to: usize) {
        let w = self.code[at / 4];
        let d = (to as i64 - at as i64) >> 2;
        let lim = self.soft_reach.unwrap_or(1 << 18);
        if !(-lim..lim).contains(&d) {
            assert!(self.soft_reach.is_some(), "B.cond/CBZ out of reach");
            self.lost_reach = true;
            return;
        }
        let off = d as u32 & 0x7ffff;
        self.code[at / 4] = (w & 0xff00_001f) | off << 5;
    }
    pub fn bcond(&mut self, c: Cond, from: usize, to: usize) {
        let off = ((to as i64 - from as i64) >> 2) as u32 & 0x7ffff;
        self.e(0x5400_0000 | off << 5 | c as u32);
    }
    /// CBZ/CBNZ placeholder (fixed up with [`Asm::fix_cbz`] / [`Asm::fix_bcond`], same imm19 field).
    pub fn cbz_fwd(&mut self, sf: bool, nz: bool, rt: R) -> usize {
        let p = self.pos();
        self.e(if sf { 0xB400_0000 } else { 0x3400_0000 } | (nz as u32) << 24 | zr(rt));
        p
    }
    /// CBZ/CBNZ directly to `to` (caller checks [`cbz_reaches`]).
    pub fn cbz(&mut self, sf: bool, nz: bool, rt: R, from: usize, to: usize) {
        assert!(cbz_reaches(from, to), "CBZ out of reach");
        let off = ((to as i64 - from as i64) >> 2) as u32 & 0x7ffff;
        self.e(if sf { 0xB400_0000 } else { 0x3400_0000 } | (nz as u32) << 24 | off << 5 | zr(rt));
    }
    /// TBZ/TBNZ placeholder (imm14).
    pub fn tbz_fwd(&mut self, nz: bool, rt: R, bit: u32) -> usize {
        debug_assert!(bit < 64, "TBZ bit {bit} out of range");
        let p = self.pos();
        self.e(0x3600_0000 | (nz as u32) << 24 | (bit >> 5) << 31 | (bit & 31) << 19 | zr(rt));
        p
    }
    /// TBZ/TBNZ directly to `to` (caller checks [`tbz_reaches`]).
    pub fn tbz(&mut self, nz: bool, rt: R, bit: u32, from: usize, to: usize) {
        debug_assert!(bit < 64, "TBZ bit {bit} out of range");
        assert!(tbz_reaches(from, to), "TBZ out of reach");
        let off = ((to as i64 - from as i64) >> 2) as u32 & 0x3fff;
        self.e(0x3600_0000
            | (nz as u32) << 24
            | (bit >> 5) << 31
            | (bit & 31) << 19
            | off << 5
            | zr(rt));
    }
    /// Fix up a forward branch from [`Asm::bcond_fwd`], [`Asm::cbz_fwd`] or [`Asm::tbz_fwd`].
    pub fn fix_any(&mut self, at: usize, to: usize) {
        if self.code[at / 4] & 0x7e00_0000 == 0x3600_0000 {
            self.fix_tbz(at, to);
        } else if self.code[at / 4] & 0x7e00_0000 == 0x3400_0000 {
            self.fix_cbz(at, to);
        } else {
            self.fix_bcond(at, to);
        }
    }
    /// Fix up a forward CBZ/CBNZ (±1 MiB imm19).
    pub fn fix_cbz(&mut self, at: usize, to: usize) {
        debug_assert_eq!(self.code[at / 4] & 0x7e00_0000, 0x3400_0000);
        self.fix_bcond(at, to);
    }
    pub fn fix_tbz(&mut self, at: usize, to: usize) {
        let w = self.code[at / 4];
        let d = (to as i64 - at as i64) >> 2;
        if !(-(1 << 13)..1 << 13).contains(&d) {
            assert!(self.soft_reach.is_some(), "TBZ out of reach");
            self.lost_reach = true;
            return;
        }
        let off = d as u32 & 0x3fff;
        self.code[at / 4] = (w & 0xfff8_001f) | off << 5;
    }
    pub fn br(&mut self, rn: R) {
        self.e(0xD61F_0000 | zr(rn) << 5);
    }
    pub fn blr(&mut self, rn: R) {
        self.e(0xD63F_0000 | zr(rn) << 5);
    }
    pub fn ret(&mut self) {
        self.e(0xD65F_03C0);
    }
    /// RET Xn (predicted through the hardware return stack, pairs with BL).
    pub fn ret_reg(&mut self, rn: R) {
        self.e(0xD65F_0000 | zr(rn) << 5);
    }
    /// ADR rd, pc + delta (±1 MiB).
    pub fn adr(&mut self, rd: R, delta: i64) {
        let d = delta as u32;
        self.e(0x1000_0000 | (d & 3) << 29 | ((d >> 2) & 0x7ffff) << 5 | zr(rd));
    }
    pub fn brk(&mut self, imm: u32) {
        self.e(0xD420_0000 | (imm & 0xffff) << 5);
    }

    // ---- SIMD ----
    pub fn vmov(&mut self, vd: V, vn: V) {
        self.e(0x4EA0_1C00 | vn << 16 | vn << 5 | vd);
    }
    vvv!(vadd, 0x4E20_8400);
    vvv!(vsub, 0x6E20_8400);
    vvv!(cmeq, 0x6E20_8C00);
    vvv!(cmgt, 0x4E20_3400);
    vvv!(sqadd, 0x4E20_0C00);
    vvv!(uqadd, 0x6E20_0C00);
    vvv!(sqsub, 0x4E20_2C00);
    vvv!(uqsub, 0x6E20_2C00);
    vvv!(umin, 0x6E20_6C00);
    vvv!(umax, 0x6E20_6400);
    vvv!(smin, 0x4E20_6C00);
    vvv!(smax, 0x4E20_6400);
    vvv!(urhadd, 0x6E20_1400);
    vvv!(vmul, 0x4E20_9C00);
    vvv!(zip1, 0x4E00_3800);
    vvv!(zip2, 0x4E00_7800);
    vvv!(uzp1, 0x4E00_1800);
    vvv!(uzp2, 0x4E00_5800);
    vvv!(addp, 0x4E20_BC00);
    vlogic!(vand, 0x4E20_1C00);
    vlogic!(vbic, 0x4E60_1C00);
    vlogic!(vorr, 0x4EA0_1C00);
    vlogic!(veor, 0x6E20_1C00);
    vlogic!(bsl, 0x6E60_1C00);
    vlogic!(bit, 0x6EA0_1C00);
    vlogic!(bif, 0x6EE0_1C00);
    /// Floating point vector ops: `dbl` selects 2D, else 4S.
    pub fn fadd_v(&mut self, dbl: bool, vd: V, vn: V, vm: V) {
        self.e(0x4E20_D400 | (dbl as u32) << 22 | vm << 16 | vn << 5 | vd);
    }
    pub fn fsub_v(&mut self, dbl: bool, vd: V, vn: V, vm: V) {
        self.e(0x4EA0_D400 | (dbl as u32) << 22 | vm << 16 | vn << 5 | vd);
    }
    pub fn fmul_v(&mut self, dbl: bool, vd: V, vn: V, vm: V) {
        self.e(0x6E20_DC00 | (dbl as u32) << 22 | vm << 16 | vn << 5 | vd);
    }
    pub fn fdiv_v(&mut self, dbl: bool, vd: V, vn: V, vm: V) {
        self.e(0x6E20_FC00 | (dbl as u32) << 22 | vm << 16 | vn << 5 | vd);
    }
    pub fn fsqrt_v(&mut self, dbl: bool, vd: V, vn: V) {
        self.e(0x6EA1_F800 | (dbl as u32) << 22 | vn << 5 | vd);
    }
    pub fn fcmeq_v(&mut self, dbl: bool, vd: V, vn: V, vm: V) {
        self.e(0x4E20_E400 | (dbl as u32) << 22 | vm << 16 | vn << 5 | vd);
    }
    pub fn fcmgt_v(&mut self, dbl: bool, vd: V, vn: V, vm: V) {
        self.e(0x6EA0_E400 | (dbl as u32) << 22 | vm << 16 | vn << 5 | vd);
    }
    pub fn fcmge_v(&mut self, dbl: bool, vd: V, vn: V, vm: V) {
        self.e(0x6E20_E400 | (dbl as u32) << 22 | vm << 16 | vn << 5 | vd);
    }
    /// NOT vd.16b, vn.16b
    pub fn vnot(&mut self, vd: V, vn: V) {
        self.e(0x6E20_5800 | vn << 5 | vd);
    }
    /// FCMEQ / FCMGE (scalar): lane 0 only.
    pub fn fcmeq_s(&mut self, dbl: bool, vd: V, vn: V, vm: V) {
        self.e(0x5E20_E400 | (dbl as u32) << 22 | vm << 16 | vn << 5 | vd);
    }
    /// FCMEQ vd.4s/2d, vn, #0.0
    pub fn fcmeq0_v(&mut self, dbl: bool, vd: V, vn: V) {
        self.e(0x4EA0_D800 | (dbl as u32) << 22 | vn << 5 | vd);
    }
    /// FCMEQ sd/dd, sn/dn, #0.0
    pub fn fcmeq0_s(&mut self, dbl: bool, vd: V, vn: V) {
        self.e(0x5EA0_D800 | (dbl as u32) << 22 | vn << 5 | vd);
    }
    /// CMEQ dd, dn, #0 (scalar, integer: all ones where the 64 bits are zero)
    pub fn cmeq0_d(&mut self, vd: V, vn: V) {
        self.e(0x5EE0_9800 | vn << 5 | vd);
    }
    pub fn fcmge_s(&mut self, dbl: bool, vd: V, vn: V, vm: V) {
        self.e(0x7E20_E400 | (dbl as u32) << 22 | vm << 16 | vn << 5 | vd);
    }
    /// SCVTF vd.2d, vn.2d
    pub fn scvtf_2d(&mut self, vd: V, vn: V) {
        self.e(0x4E61_D800 | vn << 5 | vd);
    }
    /// SCVTF vd.4s, vn.4s
    pub fn scvtf_4s(&mut self, vd: V, vn: V) {
        self.e(0x4E21_D800 | vn << 5 | vd);
    }
    /// FCMGT (scalar): lane 0 only (no flags from the other lanes).
    pub fn fcmgt_s(&mut self, dbl: bool, vd: V, vn: V, vm: V) {
        self.e(0x7EA0_E400 | (dbl as u32) << 22 | vm << 16 | vn << 5 | vd);
    }
    /// FACGT (scalar): all ones when |vn| > |vm| (a NaN operand raises IOC).
    pub fn facgt_s(&mut self, dbl: bool, vd: V, vn: V, vm: V) {
        self.e(0x7EA0_EC00 | (dbl as u32) << 22 | vm << 16 | vn << 5 | vd);
    }
    /// Scalar FP op (type: false = single, true = double). opcode: 0 mul, 1 div, 2 add, 3 sub.
    fn fp_scalar(&mut self, op: u32, dbl: bool, vd: V, vn: V, vm: V) {
        self.e(0x1E20_0800 | (dbl as u32) << 22 | vm << 16 | op << 12 | vn << 5 | vd);
    }
    pub fn fmul_s(&mut self, dbl: bool, vd: V, vn: V, vm: V) {
        self.fp_scalar(0, dbl, vd, vn, vm);
    }
    pub fn fdiv_s(&mut self, dbl: bool, vd: V, vn: V, vm: V) {
        self.fp_scalar(1, dbl, vd, vn, vm);
    }
    pub fn fadd_s(&mut self, dbl: bool, vd: V, vn: V, vm: V) {
        self.fp_scalar(2, dbl, vd, vn, vm);
    }
    pub fn fsub_s(&mut self, dbl: bool, vd: V, vn: V, vm: V) {
        self.fp_scalar(3, dbl, vd, vn, vm);
    }
    pub fn fcmpe_s(&mut self, dbl: bool, vn: V, vm: V) {
        self.e(0x1E20_2010 | (dbl as u32) << 22 | vm << 16 | vn << 5);
    }
    pub fn fcmp_s(&mut self, dbl: bool, vn: V, vm: V) {
        self.e(0x1E20_2000 | (dbl as u32) << 22 | vm << 16 | vn << 5);
    }
    /// SCVTF (scalar, from GPR): sf = 64-bit source, dbl = double destination.
    pub fn scvtf(&mut self, sf: bool, dbl: bool, vd: V, rn: R) {
        self.e(0x1E22_0000 | (sf as u32) << 31 | (dbl as u32) << 22 | zr(rn) << 5 | vd);
    }
    /// FMOV between GPR and FP register: to_fp moves rn -> vd (zeroing the rest).
    pub fn fmov_to_fp(&mut self, dbl: bool, vd: V, rn: R) {
        self.e(if dbl { 0x9E67_0000 } else { 0x1E27_0000 } | zr(rn) << 5 | vd);
    }
    pub fn fmov_from_fp(&mut self, dbl: bool, rd: R, vn: V) {
        self.e(if dbl { 0x9E66_0000 } else { 0x1E26_0000 } | vn << 5 | zr(rd));
    }
    /// FMOV dd, dn (64-bit scalar copy, zeroing the upper half).
    /// FNEG / FABS dd, dn
    pub fn fneg_d(&mut self, vd: V, vn: V) {
        self.e(0x1E61_4000 | vn << 5 | vd);
    }
    pub fn fabs_d(&mut self, vd: V, vn: V) {
        self.e(0x1E60_C000 | vn << 5 | vd);
    }
    /// FCVT dd, sn (single to double) / FCVT sd, dn (double to single)
    pub fn fcvt_ds(&mut self, vd: V, vn: V) {
        self.e(0x1E22_C000 | vn << 5 | vd);
    }
    pub fn fcvt_sd(&mut self, vd: V, vn: V) {
        self.e(0x1E62_4000 | vn << 5 | vd);
    }
    /// FMSUB dd = da - dn * dm (one rounding)
    pub fn fmsub_d(&mut self, vd: V, vn: V, vm: V, va: V) {
        self.e(0x1F40_8000 | vm << 16 | va << 10 | vn << 5 | vd);
    }
    /// FNMSUB dd = dn * dm - da (one rounding)
    pub fn fnmsub_d(&mut self, vd: V, vn: V, vm: V, va: V) {
        self.e(0x1F60_8000 | vm << 16 | va << 10 | vn << 5 | vd);
    }
    /// FRINTN dd, dn (round to nearest, ties to even)
    pub fn frintn_d(&mut self, vd: V, vn: V) {
        self.e(0x1E64_4000 | vn << 5 | vd);
    }
    /// FRINTP dd, dn (toward +inf)
    pub fn frintp_d(&mut self, vd: V, vn: V) {
        self.e(0x1E64_C000 | vn << 5 | vd);
    }
    /// FRINTM dd, dn (toward -inf)
    pub fn frintm_d(&mut self, vd: V, vn: V) {
        self.e(0x1E65_4000 | vn << 5 | vd);
    }
    /// FRINTZ dd, dn (toward zero)
    pub fn frintz_d(&mut self, vd: V, vn: V) {
        self.e(0x1E65_C000 | vn << 5 | vd);
    }
    /// FRINTN / FRINTM / FRINTP / FRINTZ (`mode` 0..3: x86's rounding-control order:
    /// nearest-even, down, up, toward zero) of a scalar single/double (`dbl`) or, `vector`, of
    /// every .4s/.2d lane. No inexact flag.
    pub fn frint(&mut self, mode: u8, dbl: bool, vector: bool, vd: V, vn: V) {
        let w = if vector {
            // 0 Q 0 01110 o2 sz 10000 1100 o1 10: o2 = up/zero, o1 = down/zero
            let (o2, o1) = match mode & 3 {
                0 => (0, 0),
                1 => (0, 1),
                2 => (1, 0),
                _ => (1, 1),
            };
            0x4E21_8800 | o2 << 23 | (dbl as u32) << 22 | o1 << 12
        } else {
            // 0001 1110 0 type 1 001 rmode 10000: rmode 00 N, 01 P, 10 M, 11 Z
            let rmode = match mode & 3 {
                0 => 0,
                1 => 2,
                2 => 1,
                _ => 3,
            };
            0x1E24_4000 | (dbl as u32) << 22 | rmode << 15
        };
        self.e(w | vn << 5 | vd);
    }
    /// FCSEL dd, dn, dm, cond (dn when `c` holds, else dm)
    pub fn fcsel_d(&mut self, vd: V, vn: V, vm: V, c: Cond) {
        self.e(0x1E60_0C00 | vm << 16 | (c as u32) << 12 | vn << 5 | vd);
    }
    /// FCMP dn, #0.0
    pub fn fcmp_zero(&mut self, dbl: bool, vn: V) {
        self.e(0x1E20_2008 | (dbl as u32) << 22 | vn << 5);
    }
    /// FCMPE sn/dn, #0.0 (IOC for a quiet NaN too)
    pub fn fcmpe_zero(&mut self, dbl: bool, vn: V) {
        self.e(0x1E20_2018 | (dbl as u32) << 22 | vn << 5);
    }
    /// FCVTNS wd/xd, dn (nearest, ties to even; saturating)
    pub fn fcvtns_d(&mut self, sf: bool, rd: R, vn: V) {
        self.e(0x1E60_0000 | (sf as u32) << 31 | vn << 5 | zr(rd));
    }
    /// DUP vd.16b, wn (every byte = wn's low byte)
    pub fn dup_16b(&mut self, vd: V, rn: R) {
        self.e(0x4E01_0C00 | zr(rn) << 5 | vd);
    }
    /// USHL / SSHL (`signed`) vd, vn, vm on lanes of `sz` (0 B, 1 H, 2 S, 3 D), Q=1: each lane
    /// shifted by the signed low byte of vm's lane (negative: right; a count of the lane width
    /// or more gives 0, or the sign for SSHL right shifts)
    pub fn shl_reg_v(&mut self, signed: bool, sz: u32, vd: V, vn: V, vm: V) {
        self.e(if signed { 0x4E20_4400 } else { 0x6E20_4400 } | sz << 22 | vm << 16 | vn << 5 | vd);
    }
    /// FCVTL vd.2d, vn.2s (the low two singles widened; FPCR rounding is not involved)
    pub fn fcvtl_2d(&mut self, vd: V, vn: V) {
        self.e(0x0E61_7800 | vn << 5 | vd);
    }
    /// FCVTN vd.2s, vn.2d (rounded by FPCR; the upper 64 bits of vd are zeroed)
    pub fn fcvtn_2s(&mut self, vd: V, vn: V) {
        self.e(0x0E61_6800 | vn << 5 | vd);
    }
    /// FCVTN2 vd.4s, vn.2d (the upper two singles of vd; the lower two kept)
    pub fn fcvtn2_4s(&mut self, vd: V, vn: V) {
        self.e(0x4E61_6800 | vn << 5 | vd);
    }
    /// FCVTL vd.4s, vn.4h (the low four halves widened; exact, FZ16 not applied)
    pub fn fcvtl_4s_h(&mut self, vd: V, vn: V) {
        self.e(0x0E21_7800 | vn << 5 | vd);
    }
    /// FCVTL2 vd.4s, vn.8h (the high four halves widened)
    pub fn fcvtl2_4s_h(&mut self, vd: V, vn: V) {
        self.e(0x4E21_7800 | vn << 5 | vd);
    }
    /// FCVTN vd.4h, vn.4s (rounded by FPCR, FZ16 not applied; the upper 64 bits of vd zeroed)
    pub fn fcvtn_4h(&mut self, vd: V, vn: V) {
        self.e(0x0E21_6800 | vn << 5 | vd);
    }
    /// FCVTN2 vd.8h, vn.4s (the upper four halves of vd; the lower four kept)
    pub fn fcvtn2_8h(&mut self, vd: V, vn: V) {
        self.e(0x4E21_6800 | vn << 5 | vd);
    }
    /// CNT vd.8b, vn.8b (the bits set in each byte)
    pub fn cnt_8b(&mut self, vd: V, vn: V) {
        self.e(0x0E20_5800 | vn << 5 | vd);
    }
    /// ADDV bd, vn.8b (the sum of the low eight bytes; the rest of vd zeroed)
    /// ADDV sd, vn.4s
    pub fn addv_s(&mut self, vd: V, vn: V) {
        self.e(0x4EB1_B800 | vn << 5 | vd);
    }
    pub fn addv_8b(&mut self, vd: V, vn: V) {
        self.e(0x0E31_B800 | vn << 5 | vd);
    }
    /// FCVTZS (`trunc`) / FCVTNS vd.4s, vn.4s (saturating; NaN -> 0)
    pub fn fcvt_4s(&mut self, trunc: bool, vd: V, vn: V) {
        self.e(if trunc { 0x4EA1_B800 } else { 0x4E21_A800 } | vn << 5 | vd);
    }
    /// MRS xt, CNTVCT_EL0 (the virtual counter, readable at EL0 on macOS)
    pub fn mrs_cntvct(&mut self, rt: R) {
        self.e(0xD53B_E040 | zr(rt));
    }
    /// MRS xt, CNTVCTSS_EL0 (S3_3_C14_C0_6, FEAT_ECV): the self-synchronised view of the
    /// virtual counter, read in program order without an ISB
    pub fn mrs_cntvctss(&mut self, rt: R) {
        self.e(0xD53B_E0C0 | zr(rt));
    }
    /// ISB (SY)
    pub fn isb(&mut self) {
        self.e(0xD503_3FDF);
    }
    pub fn fmov_d(&mut self, vd: V, vn: V) {
        self.e(0x1E60_4000 | vn << 5 | vd);
    }
    /// FMOV dd, #imm (the 8-bit encoded immediate: 0x70 = 1.0, 0x60 = 0.5)
    pub fn fmov_d_imm(&mut self, vd: V, imm8: u32) {
        self.e(0x1E60_1000 | (imm8 & 0xff) << 13 | vd);
    }
    /// INS vd.<T>[di], vn.<T>[si]; `esize` in bytes (4 or 8).
    pub fn ins(&mut self, esize: u8, vd: V, di: u32, vn: V, si: u32) {
        let (imm5, imm4) = match esize {
            1 => ((di << 1) | 1, si),
            2 => ((di << 2) | 2, si << 1),
            4 => ((di << 3) | 4, si << 2),
            _ => ((di << 4) | 8, si << 3),
        };
        self.e(0x6E00_0400 | imm5 << 16 | imm4 << 11 | vn << 5 | vd);
    }
    /// UMOV xd, vn.d[1]
    pub fn umov_d1(&mut self, rd: R, vn: V) {
        self.e(0x4E18_3C00 | vn << 5 | zr(rd));
    }
    /// INS vd.d[1], xn
    pub fn ins_d1_gpr(&mut self, vd: V, rn: R) {
        self.e(0x4E18_1C00 | zr(rn) << 5 | vd);
    }
    /// FMAXV sd, vn.4s (NaN-propagating max across lanes).
    pub fn fmaxv_s(&mut self, vd: V, vn: V) {
        self.e(0x6E30_F800 | vn << 5 | vd);
    }
    /// FMAX vd, vn, vm (4S or 2D; NaN-propagating on Arm, but on a thread in the x86-64
    /// compatibility mode a NaN in either operand gives the second one and raises IOC for a
    /// quiet one, per nanprobe: never a NaN screen; tests/fp_screens.rs).
    pub fn fmax_v(&mut self, dbl: bool, vd: V, vn: V, vm: V) {
        self.e(0x4E20_F400 | (dbl as u32) << 22 | vm << 16 | vn << 5 | vd);
    }
    /// FMINNM dd, dn, dm (scalar; a NaN operand gives the other one).
    pub fn fminnm_d(&mut self, vd: V, vn: V, vm: V) {
        self.e(0x1E60_7800 | vm << 16 | vn << 5 | vd);
    }
    /// ORR vd.8b, vn.8b, vm.8b.
    pub fn orr_8b(&mut self, vd: V, vn: V, vm: V) {
        self.e(0x0EA0_1C00 | vm << 16 | vn << 5 | vd);
    }
    /// FMAXP dd, vn.2d (scalar pairwise max, NaN-propagating).
    pub fn fmaxp_d(&mut self, vd: V, vn: V) {
        self.e(0x7E70_F800 | vn << 5 | vd);
    }
    /// UMINV sd, vn.4s
    pub fn uminv_s(&mut self, vd: V, vn: V) {
        self.e(0x6EB1_A800 | vn << 5 | vd);
    }
    /// Whether some lane of `v` (4 singles or 2 doubles) is a NaN, into `t` and NZCV: the
    /// condition returned holds when one is. FMAXV/FMAXP and an FCMP (B.VS); under FPCR.AH = 1
    /// (`afp`, Config::afp), where FMAXV and FMAXP too give the second operand for a NaN, the
    /// FCMEQ mask through UMINV and an FCMP: all ones, a quiet NaN, when no lane is one (B.VC).
    pub fn nan_lanes(&mut self, afp: bool, dbl: bool, t: V, v: V) -> Cond {
        if afp {
            self.fcmeq_v(dbl, t, v, v);
            self.uminv_s(t, t);
            self.fcmp_s(false, t, t);
            return Cond::Vc;
        }
        if dbl {
            self.fmaxp_d(t, v);
        } else {
            self.fmaxv_s(t, v);
        }
        self.fcmp_s(dbl, t, t);
        Cond::Vs
    }
    /// FSQRT (scalar).
    pub fn fsqrt_s(&mut self, dbl: bool, vd: V, vn: V) {
        self.e(0x1E21_C000 | (dbl as u32) << 22 | vn << 5 | vd);
    }
    /// EXT vd.16b, vn.16b, vm.16b, #index
    pub fn ext(&mut self, vd: V, vn: V, vm: V, index: u32) {
        self.e(0x6E00_0000 | vm << 16 | index << 11 | vn << 5 | vd);
    }
    /// CMEQ vd, vn, #0 / CMTST vd, vn, vm (sz: 2 = S, 3 = D lanes)
    pub fn cmeq0_v(&mut self, sz: u32, vd: V, vn: V) {
        self.e(0x4E20_9800 | sz << 22 | vn << 5 | vd);
    }
    pub fn cmtst_v(&mut self, sz: u32, vd: V, vn: V, vm: V) {
        self.e(0x4E20_8C00 | sz << 22 | vm << 16 | vn << 5 | vd);
    }
    /// CMHI vd, vn, vm (unsigned higher)
    pub fn cmhi_v(&mut self, sz: u32, vd: V, vn: V, vm: V) {
        self.e(0x6E20_3400 | sz << 22 | vm << 16 | vn << 5 | vd);
    }
    /// CMLT vd, vn, #0 (signed: the sign bit)
    pub fn cmlt0_v(&mut self, sz: u32, vd: V, vn: V) {
        self.e(0x4E20_A800 | sz << 22 | vn << 5 | vd);
    }
    /// DUP vd.2d/4s, xn/wn
    pub fn dup_gpr(&mut self, dbl: bool, vd: V, rn: R) {
        self.e(if dbl { 0x4E08_0C00 } else { 0x4E04_0C00 } | zr(rn) << 5 | vd);
    }
    /// DUP vd.16b/8h, wn (`sz` 0 = B, 1 = H)
    pub fn dup_w(&mut self, sz: u32, vd: V, rn: R) {
        self.e(0x4E00_0C00 | (1 << sz) << 16 | zr(rn) << 5 | vd);
    }
    /// DUP vd.16b/8h, vn.b[idx] / vn.h[idx] (`sz` 0 = B, 1 = H)
    pub fn dup_elem(&mut self, sz: u32, vd: V, vn: V, idx: u32) {
        let imm5 = (idx << 1 | 1) << sz;
        self.e(0x4E00_0400 | imm5 << 16 | vn << 5 | vd);
    }
    /// SHRN vd.8b, vn.8h, #4: a 64-bit mask of a byte compare's result (4 bits per byte) or
    /// a halfword compare's (8 bits per halfword)
    pub fn shrn4_8b(&mut self, vd: V, vn: V) {
        self.e(0x0F0C_8400 | vn << 5 | vd);
    }
    /// UMAXV sd, vn.4s
    pub fn umaxv_s(&mut self, vd: V, vn: V) {
        self.e(0x6EB0_A800 | vn << 5 | vd);
    }
    /// [`BASES`]`[n]` of `b` into `x` (one word; n = 0 is a MOV).
    fn lane_base(&mut self, n: usize, x: V, b: V) {
        match n {
            0 => self.vmov(x, b),
            1..=4 => self.dup_s(x, b, n as u32 - 1),
            5..=7 => self.ext(x, b, b, 4 * (n as u32 - 4)),
            8 => self.rev64_4s(x, b),
            9 => self.perm(Perm::Zip1, 2, x, b, b),
            10 => self.perm(Perm::Zip2, 2, x, b, b),
            11 => self.perm(Perm::Uzp1, 2, x, b, b),
            12 => self.perm(Perm::Uzp2, 2, x, b, b),
            13 => self.perm(Perm::Trn1, 2, x, b, b),
            14 => self.perm(Perm::Trn2, 2, x, b, b),
            _ => self.dup_elem(3, x, b, n as u32 - 15),
        }
    }

    /// OPT-X64 SHUF2 (Config::shuf_two): the words of [`Self::shuf2`] for SHUFPS `imm`, or
    /// None when it would take more than four (the four INS and a MOV then stay cheaper).
    pub fn shuf2_cost(imm: u32) -> Option<u32> {
        let p = shuf2_plan(imm);
        (p.cost <= 4).then_some(p.cost)
    }

    /// OPT-X64 SHUF2 (Config::shuf_two): two-source SHUFPS `dn`, `b`, `imm` (lanes 0-1 from
    /// `dn`, 2-3 from `b`) as two independent pair moves and one combine (FEX's VZip / VExtr
    /// forms, TRANSLATOR-GAP 6): `dn`'s pair lands in either 64-bit half of `t` (or stays in
    /// `dn`), `b`'s in either half of `u` (or stays in `b`), each by one permute of
    /// [`BASES`] or two INS, then ZIP1.2D / ZIP2.2D / EXT #8 / INS.D writes `dn`. The two
    /// pair moves have no dependency on each other (two words of latency instead of the INS
    /// chain's five). `t` is scratch other than `dn` and `b`; `u` is scratch other than
    /// `dn` and `t`, and may be `b` (a loaded memory operand, then rewritten in place).
    pub fn shuf2(&mut self, dn: V, b: V, imm: u32, t: V, u: V) {
        let p = shuf2_plan(imm);
        let x = self.pair(&p.lo, dn, t);
        let y = self.pair(&p.hi, b, u);
        match (p.lo.pos, p.hi.pos) {
            (0, 0) => self.perm(Perm::Zip1, 3, dn, x, y),
            (2, 2) => self.perm(Perm::Zip2, 3, dn, x, y),
            (2, _) => self.ext(dn, x, y, 8),
            _ => {
                if x != dn {
                    self.ins(8, x, 1, y, 1);
                    self.vmov(dn, x);
                } else {
                    self.ins(8, dn, 1, y, 1);
                }
            }
        }
    }

    /// A [`Pair`] move of source `s` into `d` (or none: `s` itself); the register holding it.
    fn pair(&mut self, m: &Pair, s: V, d: V) -> V {
        match m.how {
            PairHow::Stay => s,
            PairHow::Base(n) => {
                self.lane_base(n, d, s);
                d
            }
            PairHow::Ins(x, y) => {
                let q = m.pos;
                // (in place when d is s: the lane written first is one the other INS does not
                // read; both reading the other's lane is the swap, a REV64 base)
                if y == q && d == s {
                    self.ins(4, d, q + 1, s, y);
                    self.ins(4, d, q, s, x);
                } else {
                    self.ins(4, d, q, s, x);
                    self.ins(4, d, q + 1, s, y);
                }
                d
            }
        }
    }

    /// XLAT-2X SHUF1 (Config::shuf_single): lanes `imm` (two bits per lane, as PSHUFD's) of
    /// `b` into `dn`: the one-word permute of `b` that puts the most lanes in place (DUP, EXT,
    /// REV64, ZIP/UZP/TRN, a 64-bit DUP), then an INS per other lane, into `dn` directly when
    /// it is another register; when `dn` is `b`, either a copy in `t` and an INS per moved
    /// lane, or the permute and INSes in `t` and a MOV back. `t` is a scratch register other
    /// than both, written only when `dn` is `b`.
    pub fn lanes4(&mut self, dn: V, b: V, imm: u32, t: V) {
        let sel = [imm & 3, (imm >> 2) & 3, (imm >> 4) & 3, (imm >> 6) & 3];
        let off = |p: &[u32; 4]| (0..4).filter(|&k| p[k] != sel[k]).count();
        let (best, fixes) = (1..BASES.len())
            .map(|n| (n, off(&BASES[n])))
            .min_by_key(|&(_, f)| f)
            .expect("bases");
        let moved = off(&BASES[0]);
        let base = |a: &mut Self, n: usize, x: V| a.lane_base(n, x, b);
        if dn != b {
            let n = if moved <= fixes { 0 } else { best };
            base(self, n, dn);
            for (k, (&p, &s)) in BASES[n].iter().zip(&sel).enumerate() {
                if p != s {
                    self.ins(4, dn, k as u32, b, s);
                }
            }
        } else if moved <= fixes + 1 {
            if moved == 0 {
                return;
            }
            self.vmov(t, b);
            for (k, &s) in sel.iter().enumerate() {
                if s != k as u32 {
                    self.ins(4, b, k as u32, t, s);
                }
            }
        } else {
            base(self, best, t);
            for (k, (&p, &s)) in BASES[best].iter().zip(&sel).enumerate() {
                if p != s {
                    self.ins(4, t, k as u32, b, s);
                }
            }
            self.vmov(b, t);
        }
    }
    /// DUP vd.4s, vn.s[index]
    pub fn dup_s(&mut self, vd: V, vn: V, index: u32) {
        self.e(0x4E04_0400 | (index << 3) << 16 | vn << 5 | vd);
    }
    /// MOVI vd.16b, #imm8
    pub fn movi_16b(&mut self, vd: V, imm8: u32) {
        self.e(0x4F00_E400 | (imm8 >> 5) << 16 | (imm8 & 31) << 5 | vd);
    }
    /// TBL vd.16b, {vn.16b}, vm.16b (indices >= 16 give 0)
    pub fn tbl1(&mut self, vd: V, vn: V, vm: V) {
        self.e(0x4E00_0000 | vm << 16 | vn << 5 | vd);
    }
    /// TBL vd.16b, {vn.16b, vn+1.16b}, vm.16b (indices >= 32 give 0)
    pub fn tbl2(&mut self, vd: V, vn: V, vm: V) {
        self.e(0x4E00_2000 | vm << 16 | vn << 5 | vd);
    }
    /// AESE vd.16b, vn.16b (FEAT_AES, every Apple chip): vd = SubBytes(ShiftRows(vd ^ vn))
    pub fn aese(&mut self, vd: V, vn: V) {
        self.e(0x4E28_4800 | vn << 5 | vd);
    }
    /// AESD vd.16b, vn.16b: vd = InvSubBytes(InvShiftRows(vd ^ vn))
    pub fn aesd(&mut self, vd: V, vn: V) {
        self.e(0x4E28_5800 | vn << 5 | vd);
    }
    /// AESMC vd.16b, vn.16b: MixColumns
    pub fn aesmc(&mut self, vd: V, vn: V) {
        self.e(0x4E28_6800 | vn << 5 | vd);
    }
    /// AESIMC vd.16b, vn.16b: InvMixColumns
    pub fn aesimc(&mut self, vd: V, vn: V) {
        self.e(0x4E28_7800 | vn << 5 | vd);
    }
    /// MOVI vd.2d, #0
    pub fn vzero(&mut self, vd: V) {
        self.e(0x6F00_E400 | vd);
    }
    /// SHL / USHR / SSHR by immediate on lanes of `esize` bytes (shift must be valid).
    pub fn shl_v(&mut self, esize: u8, vd: V, vn: V, sh: u32) {
        let bits = esize as u32 * 8;
        let immhb = bits + sh;
        self.e(0x4F00_5400 | immhb << 16 | vn << 5 | vd);
    }
    pub fn ushr_v(&mut self, esize: u8, vd: V, vn: V, sh: u32) {
        let bits = esize as u32 * 8;
        let immhb = 2 * bits - sh;
        self.e(0x6F00_0400 | immhb << 16 | vn << 5 | vd);
    }
    pub fn sshr_v(&mut self, esize: u8, vd: V, vn: V, sh: u32) {
        let bits = esize as u32 * 8;
        let immhb = 2 * bits - sh;
        self.e(0x4F00_0400 | immhb << 16 | vn << 5 | vd);
    }
    /// FMLA / FMLS vd.4s|2d, vn, vm (vd += / -= vn * vm, one rounding).
    pub fn fmla_v(&mut self, dbl: bool, vd: V, vn: V, vm: V) {
        self.e(0x4E20_CC00 | (dbl as u32) << 22 | vm << 16 | vn << 5 | vd);
    }
    pub fn fmls_v(&mut self, dbl: bool, vd: V, vn: V, vm: V) {
        self.e(0x4EA0_CC00 | (dbl as u32) << 22 | vm << 16 | vn << 5 | vd);
    }
    /// FNEG vd.4s|2d, vn.
    pub fn fneg_v(&mut self, dbl: bool, vd: V, vn: V) {
        self.e(0x6EA0_F800 | (dbl as u32) << 22 | vn << 5 | vd);
    }
    /// Scalar FMADD (`k` 0: da + dn*dm), FMSUB (1: da - dn*dm), FNMADD (2: -da - dn*dm),
    /// FNMSUB (3: -da + dn*dm), one rounding.
    pub fn fma_s(&mut self, k: u32, dbl: bool, vd: V, vn: V, vm: V, va: V) {
        self.e(0x1F00_0000
            | (dbl as u32) << 22
            | (k >> 1 & 1) << 21
            | vm << 16
            | (k & 1) << 15
            | va << 10
            | vn << 5
            | vd);
    }
}

/// The imm26 field of a B/BL at `from` to `to`. Release builds check the ±128 MiB reach too:
/// a code cache as large as the reach (XPERF-CC128, `Config::cc128`) would otherwise mislink
/// silently on a wrapped offset.
fn b_imm26(from: usize, to: usize) -> u32 {
    let d = to as i64 - from as i64;
    debug_assert!(d & 3 == 0, "B/BL from {from:#x} to {to:#x}: unaligned");
    assert!(
        (-(1i64 << 27)..1i64 << 27).contains(&d),
        "B/BL from {from:#x} to {to:#x}: beyond the ±128 MiB reach"
    );
    (d >> 2) as u32 & 0x03ff_ffff
}

/// Encoding of `B to` placed at `from`.
pub fn b_word(from: usize, to: usize) -> u32 {
    0x1400_0000 | b_imm26(from, to)
}

/// Can a B/BL at `from` reach `to` (±128 MiB)?
pub fn b_reaches(from: usize, to: usize) -> bool {
    (-(1i64 << 27)..1i64 << 27).contains(&(to as i64 - from as i64))
}

/// Can a CBZ/CBNZ at `from` reach `to` (±1 MiB, imm19)?
pub fn cbz_reaches(from: usize, to: usize) -> bool {
    let d = (to as i64 - from as i64) >> 2;
    (-(1 << 18)..1 << 18).contains(&d)
}

/// Can a TBZ/TBNZ at `from` reach `to` (±32 KiB, imm14)?
pub fn tbz_reaches(from: usize, to: usize) -> bool {
    let d = (to as i64 - from as i64) >> 2;
    (-(1 << 13)..1 << 13).contains(&d)
}

/// `LDR X17, #8` and `BR X17`: a veneer's two words, its 8-byte target after them
/// (`Jit::veneer`).
pub const LDR_X17_LIT8: u32 = 0x5800_0051;
pub const BR_X17: u32 = 0xd61f_0220;

/// NOP (an x87 zone exit's express word before it is linked, translate.rs `Tr::zone_exit`).
pub const NOP: u32 = 0xd503_201f;

/// Encoding of `BL to` placed at `from`.
pub fn bl_word(from: usize, to: usize) -> u32 {
    0x9400_0000 | b_imm26(from, to)
}

/// `w` (at `from`) retargeted to `to` when it is a conditional B.cond (`cond < 0xe`, never
/// B.AL or B.NV) whose target is `old_to` and `to` is within its ±1 MiB reach.
pub fn bcond_retarget(w: u32, from: usize, old_to: usize, to: usize) -> Option<u32> {
    if w & 0xff00_0010 != 0x5400_0000 || (w & 0xf) >= 0xe {
        return None;
    }
    let off = (((w >> 5) & 0x7ffff) << 13) as i32 >> 11; // imm19 * 4, sign-extended
    if from as i64 + off as i64 != old_to as i64 {
        return None;
    }
    let d = (to as i64 - from as i64) >> 2;
    ((-(1 << 18))..(1 << 18))
        .contains(&d)
        .then_some((w & 0xff00_001f) | ((d as u32) & 0x7ffff) << 5)
}

/// Is `w` a BL instruction?
pub fn is_bl(w: u32) -> bool {
    w & 0xfc00_0000 == 0x9400_0000
}

/// Is `w` a BLR instruction?
pub fn is_blr(w: u32) -> bool {
    w & 0xffff_fc1f == 0xd63f_0000
}

/// Can AArch64 word `w` write general-purpose register `reg` (`0..31`) or call code that may?
/// Conservative: returns `true` for calls (`BL`/`BLR`) and any encoding not explicitly recognised.
pub fn may_write_x(w: u32, reg: R) -> bool {
    if reg >= 31 || is_bl(w) || is_blr(w) {
        return true;
    }
    let rd = w & 31;
    // Data-processing — immediate: ADR/ADRP, ADD/SUB imm, logical imm, MOVN/MOVZ/MOVK, bitfield, EXTR.
    if (w >> 24) & 0x1f == 0b1_0000
        || (w >> 24) & 0x1f == 0b1_0001
        || (w >> 23) & 0x3f == 0b10_0100
        || (w >> 23) & 0x3f == 0b10_0101
        || (w >> 23) & 0x3f == 0b10_0110
        || (w >> 23) & 0x3f == 0b10_0111
    {
        return rd == reg;
    }
    // Data-processing — register: logical shifted, add/sub shifted & extended.
    if (w >> 24) & 0x1f == 0b0_1010 || (w >> 24) & 0x1f == 0b0_1011 {
        return rd == reg;
    }
    // RMIF / CCMP / CCMN write NZCV only (no GPR; RMIF's low 4 bits are the NZCV mask;
    // CCMP/CCMN require S=1 in bit 29).
    if w & 0xffe0_0c10 == 0xba00_0400 || w & 0x3fe0_0410 == 0x3a40_0000 {
        return false;
    }
    // ADC/ADCS/SBC/SBCS, CSEL/CSINC/CSINV/CSNEG, 2-source (shifts/div/crc), 1-source (clz/rbit/rev).
    if w & 0x1fe0_fc00 == 0x1a00_0000
        || w & 0x1fe0_0800 == 0x1a80_0000
        || w & 0x5fe0_0000 == 0x1ac0_0000
        || w & 0x5fe0_0000 == 0x5ac0_0000
    {
        return rd == reg;
    }
    // Non-call branches & system instructions (conservative over the HINT range: only NOP,
    // barriers, and PSTATE-immediate MSR/CFINV/XAFLAG/AXFLAG return false; PAC*/AUT* hints
    // such as 1716/SP forms write X17/X30 and fall through to true).
    if w & 0xfc00_0000 == 0x1400_0000
        || w & 0xff00_0010 == 0x5400_0000
        || w & 0x7e00_0000 == 0x3400_0000
        || w & 0x7e00_0000 == 0x3600_0000
        || w & 0xfff0_0000 == 0xd510_0000
        || w == NOP
        || w & 0xffff_f01f == 0xd503_301f
        || w & 0xfff8_f01f == 0xd500_401f
    {
        return false;
    }
    if w & 0xfff0_0000 == 0xd530_0000 {
        // MRS Xt, sysreg
        return rd == reg;
    }
    // Loads & stores: LDR (literal) GPR.
    if w & 0x3f00_0000 == 0x1800_0000 {
        return (w >> 30) != 3 && rd == reg;
    }
    // Unsigned-offset LDR/STR GPR.
    if w & 0x3f00_0000 == 0x3900_0000 {
        return (w >> 22) & 3 != 0 && rd == reg;
    }
    // Unscaled / pre-index / post-index LDR/STR GPR (idx == 2 is unprivileged: conservative).
    if w & 0x3f20_0000 == 0x3800_0000 {
        let idx = (w >> 10) & 3;
        if idx == 2 {
            return true;
        }
        let load = (w >> 22) & 3 != 0;
        return (load && rd == reg) || (idx != 0 && ((w >> 5) & 31) == reg);
    }
    // SIMD/FP unsigned-offset VLDR/VSTR and signed-offset (no-writeback) STP/LDP.
    if w & 0x3f00_0000 == 0x3d00_0000 || w & 0x3f80_0000 == 0x2d00_0000 {
        return false;
    }
    // GPR STP/LDP (non-temporal, post-index, signed-offset, pre-index).
    if w & 0x3e00_0000 == 0x2800_0000 {
        let mode = (w >> 23) & 3;
        let wb = mode == 1 || mode == 3;
        let load = (w >> 22) & 1 != 0;
        return (load && (rd == reg || ((w >> 10) & 31) == reg)) || (wb && ((w >> 5) & 31) == reg);
    }
    true
}

/// Re-encode the value of a [`Asm::mov_imm_fixed`] sequence starting at word `at` of `code`.
pub fn set_mov_imm_fixed(code: &mut [u32], at: usize, v: u64) {
    debug_assert!(
        mov_imm_fixed_value(code, at).is_some(),
        "no fixed MOVZ+3 MOVK sequence at word {at}"
    );
    for k in 0..4 {
        let w = &mut code[at + k];
        *w = (*w & !(0xffff << 5)) | (((v >> (16 * k)) & 0xffff) as u32) << 5;
    }
    debug_assert_eq!(mov_imm_fixed_value(code, at), Some(v));
}

/// The value of the fixed MOVZ + 2 MOVK sequence ([`Asm::mov_imm_fixed48`]) at word `at`.
pub fn mov_imm_fixed48_value(code: &[u32], at: usize) -> Option<u64> {
    let w0 = *code.get(at)?;
    let rd = w0 & 31;
    if w0 & 0xffe0_0000 != 0xd280_0000 {
        return None;
    }
    let mut v = ((w0 >> 5) & 0xffff) as u64;
    for k in 1..3 {
        let w = *code.get(at + k)?;
        if w & 0xffe0_0000 != 0xf280_0000 | (k as u32) << 21 || w & 31 != rd {
            return None;
        }
        v |= (((w >> 5) & 0xffff) as u64) << (16 * k);
    }
    Some(v)
}

/// Rewrite the fixed MOVZ + 2 MOVK at word `at` to load `v` (< 2^48). False (nothing
/// changed) when the words are not such a sequence or `v` does not fit.
pub fn set_mov_imm_fixed48(code: &mut [u32], at: usize, v: u64) -> bool {
    if v >> 48 != 0 || mov_imm_fixed48_value(code, at).is_none() {
        return false;
    }
    for k in 0..3 {
        let w = &mut code[at + k];
        *w = (*w & !(0xffff << 5)) | (((v >> (16 * k)) & 0xffff) as u32) << 5;
    }
    true
}

/// The value of a bitmask immediate (N, immr, imms) for a `bits`-wide register (the
/// architecture's DecodeBitMasks, immediate form), None for a reserved encoding.
pub fn decode_logical_imm(n: u32, immr: u32, imms: u32, bits: u32) -> Option<u64> {
    let combined = (n << 6) | (!imms & 0x3f);
    if combined == 0 {
        return None;
    }
    let len = 31 - combined.leading_zeros();
    if len < 1 || (bits == 32 && n != 0) {
        return None;
    }
    let size = 1u32 << len;
    let levels = size - 1;
    let (s, r) = (imms & levels, immr & levels);
    if s == levels {
        return None;
    }
    let mask = if size == 64 {
        u64::MAX
    } else {
        (1u64 << size) - 1
    };
    let welem = (1u64 << (s + 1)) - 1;
    let elem = if r == 0 {
        welem
    } else {
        ((welem >> r) | (welem << (size - r))) & mask
    };
    let mut v = 0u64;
    let mut k = 0;
    while k < bits {
        v |= elem << k;
        k += size;
    }
    Some(if bits == 32 { v & 0xffff_ffff } else { v })
}

/// The value a [`Asm::mov_imm_fixed`] sequence at word `at` loads, if it is one.
pub fn mov_imm_fixed_value(code: &[u32], at: usize) -> Option<u64> {
    let rd = code.get(at)? & 31;
    if code[at] & 0xffe0_0000 != 0xd280_0000 {
        return None;
    }
    let mut v = ((code[at] >> 5) & 0xffff) as u64;
    for k in 1..4 {
        let w = *code.get(at + k)?;
        if w & 0xffe0_0000 != 0xf280_0000 | (k as u32) << 21 || w & 31 != rd {
            return None;
        }
        v |= (((w >> 5) & 0xffff) as u64) << (16 * k);
    }
    Some(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// [`Asm::nan_lanes`] run on this host, the afp sequence too (FCMEQ, UMINV and FCMP do not
    /// depend on FPCR.AH): its condition holds exactly when some lane is a NaN, the last lane
    /// included, for 4 singles and for 2 doubles (a double whose low half is a single's NaN is
    /// not a NaN).
    #[test]
    fn nan_lanes_finds_a_nan_in_any_lane() {
        let s = |v: [u32; 4]| {
            (
                v[0] as u64 | (v[1] as u64) << 32,
                v[2] as u64 | (v[3] as u64) << 32,
            )
        };
        let (one, two) = (1f32.to_bits(), (-2f32).to_bits());
        let singles = [
            (s([one, two, 0, one]), false),
            (s([0x7fc0_0001, one, two, 0]), true),
            (s([one, two, 0, 0xffc0_0000]), true),
            (s([one, 0, 0x7f80_0001, two]), true),
        ];
        let (d1, d2) = (1f64.to_bits(), (-2f64).to_bits());
        let doubles = [
            ((d1, d2), false),
            ((0x7ff8_0000_0000_0001, d2), true),
            ((d1, 0xfff0_0000_0000_0001), true),
            ((0x3ff0_0000_7fc0_0000, 0x3ff0_0000_7fc0_0000), false),
        ];
        let mut cache = super::super::cache::CodeCache::new(1 << 21);
        for afp in [false, true] {
            for (dbl, cases) in [(false, singles), (true, doubles)] {
                let mut a = Asm::new();
                a.fmov_to_fp(true, 0, 0);
                a.ins_d1_gpr(0, 1);
                let c = a.nan_lanes(afp, dbl, 18, 0);
                a.cset(false, 0, c);
                a.ret();
                let at = cache.push(&a.code);
                // SAFETY: a leaf that reads x0/x1, writes v0, v18, x0 and NZCV (all caller-saved)
                // and returns, with this thread's write windows closed.
                let f: extern "C" fn(u64, u64) -> u64 = unsafe { std::mem::transmute(at) };
                for ((lo, hi), nan) in cases {
                    assert_eq!(
                        f(lo, hi) == 1,
                        nan,
                        "afp {afp} dbl {dbl} {lo:#018x} {hi:#018x}"
                    );
                }
            }
        }
    }

    /// Register 31 as SP and as XZR, each in its own kind of field (words from clang).
    #[test]
    fn sp_and_zr_fields() {
        let mut a = Asm::new();
        a.add_imm(true, SP, SP, 16);
        a.sub_imm(true, SP, SP, 0x40);
        a.mov_sp(16, SP);
        a.mov_sp(SP, 16);
        a.ldp(19, 20, SP, 0);
        a.stp_pre(29, 30, SP, -16);
        a.str_uoff(8, 16, SP, 8);
        a.cmp_imm(true, 3, 0);
        a.cmp(true, 3, ZR);
        a.str_uoff(8, ZR, 28, 0x10);
        a.csel(false, 4, 3, ZR, Cond::Ne);
        a.vldr(16, 18, SP, 32);
        assert_eq!(
            a.code,
            [
                0x9100_43ff,
                0xd101_03ff,
                0x9100_03f0,
                0x9100_021f,
                0xa940_53f3,
                0xa9bf_7bfd,
                0xf900_07f0,
                0xf100_007f,
                0xeb1f_007f,
                0xf900_0b9f,
                0x1a9f_1064,
                0x3dc0_0bf2,
            ]
        );
    }

    /// XZR where 31 is SP (tier 2's `cmp sp, #0` for a known-zero CF) and SP
    /// where 31 is XZR are refused.
    #[cfg(debug_assertions)]
    #[test]
    fn zr_in_an_sp_field_and_sp_in_a_zr_field_are_refused() {
        let refused: [fn(&mut Asm); 7] = [
            |a: &mut Asm| a.cmp_imm(true, ZR, 0),
            |a: &mut Asm| a.add_imm(true, 16, ZR, 1),
            |a: &mut Asm| a.ldr_uoff(8, 16, ZR, 0),
            |a: &mut Asm| {
                a.and_imm(true, ZR, 3, 0xff);
            },
            |a: &mut Asm| a.mov(true, 16, SP),
            |a: &mut Asm| a.cmp(true, SP, 3),
            |a: &mut Asm| a.str_uoff(8, SP, 28, 0),
        ];
        for f in refused {
            let mut a = Asm::new();
            assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(&mut a))).is_err());
        }
    }

    /// XPERF-CC128: B/BL encode the whole ±128 MiB reach and refuse one word beyond it.
    #[test]
    fn b_and_bl_reach_128_mib() {
        let far = (1usize << 27) - 4;
        assert_eq!(b_word(0x1000, 0x1000 + far), 0x1400_0000 | 0x01ff_ffff);
        assert_eq!(bl_word(0x1000 + far + 4, 0x1000), 0x9400_0000 | 0x0200_0000);
        assert_eq!(b_word(0x1000, 0x1000), 0x1400_0000);
        for (from, to) in [(0x1000usize, 0x1000 + far + 4), (0x1000 + far + 8, 0x1000)] {
            assert!(std::panic::catch_unwind(|| b_word(from, to)).is_err());
            assert!(std::panic::catch_unwind(|| bl_word(from, to)).is_err());
        }
    }

    /// With `soft_reach` (a function unit's translation), a B.cond fixup out of reach is
    /// recorded and leaves the word alone; one in reach is patched.
    #[test]
    fn a_soft_fixup_out_of_reach_is_recorded() {
        let mut a = Asm::new();
        let p = a.bcond_fwd(Cond::Ne);
        let w = a.code[0];
        a.soft_reach = Some(1 << 18);
        a.fix_bcond(p, 4 << 20);
        assert!(a.lost_reach);
        assert_eq!(a.code[0], w);
        a.fix_bcond(p, 8);
        assert_eq!(a.code[0], w | 2 << 5);
    }

    /// CMP (shifted register, ASR) and CCMN (immediate) as llvm-mc encodes them.
    #[test]
    fn cmp_asr_and_ccmn_imm_encode() {
        let mut a = Asm::new();
        a.cmp_asr(false, 2, 0, 31);
        a.cmp_asr(true, 2, 0, 63);
        a.ccmn_imm(false, 9, 1, 0, Cond::Vs);
        a.ccmn_imm(true, 9, 1, 0, Cond::Vs);
        assert_eq!(a.code, [0x6b80_7c5f, 0xeb80_fc5f, 0x3a41_6920, 0xba41_6920]);
    }

    /// CCMP (register) as llvm-mc encodes it.
    #[test]
    fn ccmp_encodes() {
        let mut a = Asm::new();
        a.ccmp(true, 17, 1, 0, Cond::Eq);
        a.ccmp(false, 17, 1, 0, Cond::Eq);
        a.ccmp(true, 2, 3, 4, Cond::Ne);
        assert_eq!(a.code, [0xfa41_0220, 0x7a41_0220, 0xfa43_1044]);
    }

    #[test]
    fn fixed48_round_trip() {
        let mut a = Asm::new();
        a.mov_imm_fixed48(5, 0x6fff_eae1_0040);
        assert_eq!(a.code.len(), 3);
        assert_eq!(mov_imm_fixed48_value(&a.code, 0), Some(0x6fff_eae1_0040));
        let mut c = a.code.clone();
        assert!(set_mov_imm_fixed48(&mut c, 0, 0x8000_0000_1234));
        assert_eq!(mov_imm_fixed48_value(&c, 0), Some(0x8000_0000_1234));
        assert!(!set_mov_imm_fixed48(&mut c, 0, 1 << 48));
        assert!(!set_mov_imm_fixed48(&mut c, 1, 5));
    }

    #[test]
    fn fixed_sequence_round_trip() {
        let mut a = Asm::new();
        a.movz(true, 3, 7, 0);
        a.mov_imm_fixed(16, 0x1234_5678_9abc_def0);
        a.movz(true, 3, 7, 0);
        let mut code = a.code.clone();
        for v in [
            0u64,
            1,
            u64::MAX,
            0x0000_7fff_dead_beef,
            0x8000_0000_0000_0000,
        ] {
            set_mov_imm_fixed(&mut code, 1, v);
            assert_eq!(mov_imm_fixed_value(&code, 1), Some(v));
            // only the immediates change: register and opcode bits stay
            for k in 0..4 {
                assert_eq!(code[1 + k] & !(0xffff << 5), a.code[1 + k] & !(0xffff << 5));
            }
            assert_eq!((code[0], code[5]), (a.code[0], a.code[5]));
        }
    }

    #[test]
    fn logical_immediates_decode_back() {
        for v in [
            0xffu64,
            0xffff_0000_0000_0000,
            0x5555_5555_5555_5555,
            0x0f0f_0f0f_0f0f_0f0f,
            0x7fff_ffff_ffff_fffe,
            0x0000_0000_ffff_ffff,
        ] {
            let (n, immr, imms) = logical_imm(v, 64).unwrap();
            assert_eq!(decode_logical_imm(n, immr, imms, 64), Some(v), "{v:#x}");
        }
        let (n, immr, imms) = logical_imm(0x00ff_00ff, 32).unwrap();
        assert_eq!(decode_logical_imm(n, immr, imms, 32), Some(0x00ff_00ff));
    }

    #[test]
    fn logical_immediates() {
        assert_eq!(logical_imm(0xff, 64), Some((1, 0, 7)));
        assert_eq!(logical_imm(0xff, 32), Some((0, 0, 7)));
        assert_eq!(logical_imm(0xffff_0000_0000_0000, 64), Some((1, 16, 15)));
        assert_eq!(logical_imm(0x5555_5555_5555_5555, 64), Some((0, 0, 0x3c)));
        assert_eq!(logical_imm(0x1234, 64), None);
        assert_eq!(logical_imm(0, 64), None);
    }

    #[test]
    fn may_write_x_conservative_decoder() {
        let one = |f: fn(&mut Asm)| -> u32 {
            let mut a = Asm::new();
            f(&mut a);
            assert_eq!(a.code.len(), 1);
            a.code[0]
        };
        // Direct writes to X16 / T0(9) / T1(10) / RING(24) must return true for the written reg
        // and false for unrelated regs.
        let mov_x16 = one(|a| a.mov(true, 16, 0));
        assert!(may_write_x(mov_x16, 16));
        assert!(!may_write_x(mov_x16, 9));
        assert!(!may_write_x(mov_x16, 10));
        assert!(!may_write_x(mov_x16, 24));

        let add_t0 = one(|a| a.add_imm(true, 9, 9, 1));
        assert!(may_write_x(add_t0, 9));
        assert!(!may_write_x(add_t0, 16));

        let ldr_t1 = one(|a| a.ldr_uoff(8, 10, 23, 16));
        assert!(may_write_x(ldr_t1, 10));
        assert!(!may_write_x(ldr_t1, 9));

        let ldr_lit_t0 = 0x1800_0000 | 9;
        assert!(may_write_x(ldr_lit_t0, 9));
        assert!(!may_write_x(ldr_lit_t0, 16));

        let ldp_post = one(|a| a.ldp_post(9, 10, 24, 16));
        assert!(may_write_x(ldp_post, 9));
        assert!(may_write_x(ldp_post, 10));
        assert!(may_write_x(ldp_post, 24));
        assert!(!may_write_x(ldp_post, 16));

        let str_pre_rsp = one(|a| a.str_pre_sized(8, 9, 4, -8));
        assert!(may_write_x(str_pre_rsp, 4));
        assert!(!may_write_x(str_pre_rsp, 9));
        assert!(!may_write_x(str_pre_rsp, 16));

        let stp_pre_sp = one(|a| a.stp_pre(9, 10, SP, -32));
        assert!(!may_write_x(stp_pre_sp, 9));
        assert!(!may_write_x(stp_pre_sp, 10));
        assert!(!may_write_x(stp_pre_sp, 16));

        // Calls and unknown words must conservatively return true for every register.
        let bl = bl_word(0, 16);
        let blr = one(|a| a.blr(17));
        assert!(is_bl(bl));
        assert!(is_blr(blr));
        for r in [9, 10, 16, 24] {
            assert!(may_write_x(bl, r), "BL must be conservative for x{r}");
            assert!(may_write_x(blr, r), "BLR must be conservative for x{r}");
            assert!(may_write_x(0, r), "unknown 0 must be conservative for x{r}");
            assert!(
                may_write_x(u32::MAX, r),
                "unknown 0xffffffff must be conservative for x{r}"
            );
        }

        // Flag/branch/store/SIMD words emitted in state_canon/carrier_out must return false for
        // X16/T0/T1/RING, including RMIF whose 4-bit mask equals 9 (T0) or 10 (T1)!
        let safe_words = [
            NOP,
            one(|a| a.cfinv()),
            one(|a| a.rmif(17, 63, 0b1001)), // mask == 9 (T0)
            one(|a| a.rmif(17, 63, 0b1010)), // mask == 10 (T1)
            one(|a| a.msr_nzcv(7)),
            one(|a| a.mrs_nzcv(7)),
            one(|a| a.adcs(true, ZR, 6, 7)),
            one(|a| a.sbcs(true, ZR, 6, 7)),
            one(|a| a.csel(true, 17, 17, ZR, Cond::Ls)),
            one(|a| a.lslv(true, 17, 6, 17)),
            one(|a| a.clz(true, 17, 17)),
            one(|a| a.vstr(16, 20, 28, 128)),
            one(|a| a.stp_q(20, 21, 28, 128)),
            one(|a| a.str_uoff(8, 17, 28, 64)),
            one(|a| {
                let _ = a.bcond_fwd(Cond::Eq);
            }),
            one(|a| {
                let _ = a.cbz_fwd(true, true, 17);
            }),
        ];
        for w in safe_words {
            for r in [9, 10, 16, 24] {
                assert!(!may_write_x(w, r), "word {w:#010x} must not flag x{r}");
            }
        }
    }

    /// HINT/system encodings must be conservative (PAC*/AUT* 1716/SP
    /// forms write X17/X30; only NOP, barriers, and PSTATE-immediate MSR/CFINV return false),
    /// and CCMP/CCMN must require S=1 (bit 29).
    #[test]
    fn may_write_x_hint_pac_and_ccmp_s_bit() {
        let one = |f: fn(&mut Asm)| -> u32 {
            let mut a = Asm::new();
            f(&mut a);
            assert_eq!(a.code.len(), 1);
            a.code[0]
        };
        // PAC*/AUT* 1716 forms write X17; XPACLRI and PAC*/AUT* Z/SP forms write X30.
        let pac_x17 = [
            0xd503_211f, // pacia1716
            0xd503_215f, // pacib1716
            0xd503_219f, // autia1716
            0xd503_21df, // autib1716
        ];
        for w in pac_x17 {
            assert!(
                may_write_x(w, 17),
                "PAC/AUT 1716 hint {w:#010x} must report write to X17"
            );
        }
        let pac_x30 = [
            0xd503_20ff, // xpaclri
            0xd503_231f, // paciaz
            0xd503_233f, // paciasp
            0xd503_23bf, // autiasp
        ];
        for w in pac_x30 {
            assert!(
                may_write_x(w, 30),
                "PAC/AUT LR hint {w:#010x} must report write to X30"
            );
        }

        // Valid NOP, barriers, and PSTATE-immediate MSR / CFINV / XAFLAG must return false.
        let safe_sys = [
            NOP,
            0xd503_3bbf, // dmb ish
            0xd503_3fdf, // isb
            0xd503_41ff, // msr daifset, #1
            0xd500_401f, // cfinv
            0xd500_403f, // xaflag
        ];
        for w in safe_sys {
            for r in [9, 10, 16, 17, 24, 30] {
                assert!(
                    !may_write_x(w, r),
                    "safe system word {w:#010x} must not flag x{r}"
                );
            }
        }

        // Valid CCMP/CCMN (S=1, bit 29 set) return false even when nzcv matches reg number.
        let valid_cc = [
            one(|a| a.ccmp(true, 17, 1, 9, Cond::Eq)),
            one(|a| a.ccmn_imm(true, 9, 1, 10, Cond::Vs)),
        ];
        for w in valid_cc {
            for r in [9, 10, 16, 17, 24] {
                assert!(!may_write_x(w, r), "CCMP/CCMN {w:#010x} must not flag x{r}");
            }
            // Clearing bit 29 (S=0) yields an unallocated encoding: must be conservative (true).
            let unalloc = w & !(1 << 29);
            assert!(
                may_write_x(unalloc, 16),
                "unallocated S=0 CCMP/CCMN {unalloc:#010x} must conservatively return true"
            );
        }
    }
}

/// The one-word permutes of a 4-lane register [`Asm::lane_base`] emits: each one's lanes of
/// its source, by output lane (the identity first).
const BASES: [[u32; 4]; 17] = [
    [0, 1, 2, 3],
    [0, 0, 0, 0],
    [1, 1, 1, 1],
    [2, 2, 2, 2],
    [3, 3, 3, 3],
    [1, 2, 3, 0],
    [2, 3, 0, 1],
    [3, 0, 1, 2],
    [1, 0, 3, 2],
    [0, 0, 1, 1],
    [2, 2, 3, 3],
    [0, 2, 0, 2],
    [1, 3, 1, 3],
    [0, 0, 2, 2],
    [1, 1, 3, 3],
    [0, 1, 0, 1],
    [2, 3, 2, 3],
];

/// How [`Asm::shuf2`] moves one source's two lanes into a 64-bit half.
#[derive(Clone, Copy, Debug)]
enum PairHow {
    /// Already there (the source itself).
    Stay,
    /// [`BASES`]`[n]`.
    Base(usize),
    /// Two INS of these source lanes.
    Ins(u32, u32),
}

#[derive(Clone, Copy, Debug)]
struct Pair {
    /// The half's first lane: 0 or 2.
    pos: u32,
    how: PairHow,
    cost: u32,
}

#[derive(Clone, Copy, Debug)]
struct Shuf2Plan {
    lo: Pair,
    hi: Pair,
    cost: u32,
}

/// Every way to bring lanes (x, y) of a source into a half, cheapest first per half.
fn pairs(x: u32, y: u32) -> Vec<Pair> {
    let mut v = Vec::new();
    for pos in [0, 2] {
        let at = |p: &[u32; 4]| p[pos as usize] == x && p[pos as usize + 1] == y;
        if at(&BASES[0]) {
            v.push(Pair {
                pos,
                how: PairHow::Stay,
                cost: 0,
            });
        } else if let Some(n) = (1..BASES.len()).find(|&n| at(&BASES[n])) {
            v.push(Pair {
                pos,
                how: PairHow::Base(n),
                cost: 1,
            });
        } else {
            v.push(Pair {
                pos,
                how: PairHow::Ins(x, y),
                cost: 2,
            });
        }
    }
    v
}

/// The cheapest [`Asm::shuf2`] for SHUFPS `imm` (ties: the first found, so the same
/// immediate always gets the same words).
fn shuf2_plan(imm: u32) -> Shuf2Plan {
    let s = |k: u32| (imm >> (2 * k)) & 3;
    let mut best: Option<Shuf2Plan> = None;
    for lo in pairs(s(0), s(1)) {
        for hi in pairs(s(2), s(3)) {
            let comb = match (lo.pos, hi.pos, lo.how) {
                (0, 2, PairHow::Stay) | (0, 0, _) | (2, 2, _) | (2, 0, _) => 1,
                _ => 2,
            };
            let cost = lo.cost + hi.cost + comb;
            if best.is_none_or(|b| cost < b.cost) {
                best = Some(Shuf2Plan { lo, hi, cost });
            }
        }
    }
    best.expect("plans")
}

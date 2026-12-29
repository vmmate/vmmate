//! A compact x86 / x86-64 decoder for discovery: instruction length, control flow and the operand
//! shapes the jump-table slicer reads (register moves, loads, LEA, ALU with immediates).
//!
//! It is not an emulator decoder: it classifies every encoding by length and flow only, and models
//! operands for a small set of opcodes ([`Op`]). Everything else is [`Op::Other`], which the slicer
//! treats as clobbering every register. Lengths follow the Intel SDM and AMD APM opcode maps
//! (legacy prefixes, REX, VEX, EVEX, XOP, 3DNow!); `tests/decoder_diff.rs` checks them against
//! iced-x86 on random and real code.

/// Decoding mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Mode {
    /// 32-bit protected mode (i386 PE32 images).
    X86,
    /// 64-bit long mode (x64 PE32+ images).
    X64,
}

/// Register number of RIP in [`Mem::base`].
pub const RIP: u8 = 16;
pub const RAX: u8 = 0;
pub const RCX: u8 = 1;
pub const RDX: u8 = 2;
pub const RSP: u8 = 4;
pub const RBP: u8 = 5;

/// A memory operand. Register numbers are 0..15 (RAX..R15), [`RIP`] for RIP-relative.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mem {
    pub base: Option<u8>,
    pub index: Option<u8>,
    pub scale: u8,
    pub disp: i64,
    /// An FS or GS segment override (TEB access: never an image address).
    pub seg_fs_gs: bool,
}

/// The r/m operand.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rm {
    None,
    Reg(u8),
    Mem(Mem),
}

/// ALU operation of the 00..3F / 80..83 groups.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Alu {
    Add,
    Or,
    Adc,
    Sbb,
    And,
    Sub,
    Xor,
    Cmp,
}

const ALU: [Alu; 8] = [
    Alu::Add,
    Alu::Or,
    Alu::Adc,
    Alu::Sbb,
    Alu::And,
    Alu::Sub,
    Alu::Xor,
    Alu::Cmp,
];

/// The operand shapes the slicer understands. Destination first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Op {
    /// `reg <- rm` (8A/8B).
    Mov,
    /// `rm <- reg` (88/89).
    Store,
    /// `reg/rm <- imm` (B0..BF, C6/C7 /0): destination in `rm`.
    MovImm,
    /// `reg <- sign-extend(rm32)` (63 in 64-bit mode).
    Movsxd,
    /// `reg <- zero-extend(rm8/16)` (0F B6/B7); `opsize` is the source width.
    Movzx,
    /// `reg <- sign-extend(rm8/16)` (0F BE/BF); `opsize` is the source width.
    Movsx,
    /// `reg <- address(rm)`.
    Lea,
    /// `reg <- reg op rm` (direction-1 forms).
    AluRegRm(Alu),
    /// `rm <- rm op reg` (direction-0 forms).
    AluRmReg(Alu),
    /// `rm <- rm op imm` (80/81/83, and 04/05.. with rm = rAX).
    AluRmImm(Alu),
    /// `test rm, reg` or `test rm, imm` (flags only).
    Test,
    /// `shl/shr/sar rm, imm` (C0/C1/D0/D1): the extension in `reg` (4 shl, 5 shr, 7 sar).
    Shift,
    /// `cdqe`/`cwde` (98): rAX <- sign-extend(eAX).
    Cdqe,
    Push,
    Pop,
    /// NOP, PAUSE, hint NOPs, ENDBR and prefetches: no register write.
    Nop,
    /// Anything else (clobbers every register for the slicer).
    Other,
}

/// Control flow of an instruction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Flow {
    /// Falls through.
    Seq,
    /// Direct unconditional jump to `target`.
    Jmp,
    /// Direct conditional branch (Jcc, LOOP, JrCXZ, XBEGIN): `target` or fall through.
    Jcc,
    /// Direct call to `target`.
    Call,
    /// Indirect jump through `rm`.
    JmpInd,
    /// Indirect call through `rm`.
    CallInd,
    /// Return (RET, RETF, IRET, SYSRET, SYSEXIT).
    Ret,
    /// Stops the path: INT3, HLT, UD0/1/2, INT 29h (__fastfail), far jumps and calls.
    Stop,
    /// System call or software interrupt: falls through.
    Sys,
}

/// One decoded instruction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Insn {
    pub len: u8,
    pub flow: Flow,
    pub op: Op,
    /// Operand size in bytes (1, 2, 4 or 8) of the modelled ops.
    pub opsize: u8,
    /// The ModRM reg field with REX.R (a register for the modelled ops, else the extension).
    pub reg: u8,
    pub rm: Rm,
    pub imm: i64,
    /// Branch target (direct flows) or the absolute address of a RIP-relative operand.
    pub target: Option<u64>,
    /// Condition code (0..15) of a Jcc; 16 for LOOP/JrCXZ/XBEGIN.
    pub cc: u8,
}

/// Why bytes do not decode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Bad {
    /// Fewer bytes than the encoding needs.
    Truncated,
    /// An undefined or mode-invalid encoding, or one longer than 15 bytes.
    Invalid,
}

const M: u16 = 1; // ModRM
const I8: u16 = 2; // imm8
const I16: u16 = 4; // imm16
const IZ: u16 = 8; // imm16/32 by operand size
const IV: u16 = 16; // imm16/32/64 by operand size (B8+r)
const INV64: u16 = 32; // invalid in 64-bit mode
const BAD: u16 = 64; // undefined
const PFX: u16 = 128; // legacy prefix
const MOFFS: u16 = 256; // A0..A3 address-size offset
const PTR: u16 = 512; // far pointer (9A, EA)
const REL8: u16 = 1024;
const RELZ: u16 = 2048;

const fn one_byte() -> [u16; 256] {
    let mut t = [0u16; 256];
    let mut i = 0;
    while i < 0x40 {
        t[i] = match i & 7 {
            0..=3 => M,
            4 => I8,
            5 => IZ,
            _ => 0,
        };
        i += 1;
    }
    let inv = [
        0x06, 0x07, 0x0e, 0x16, 0x17, 0x1e, 0x1f, 0x27, 0x2f, 0x37, 0x3f,
    ];
    let mut k = 0;
    while k < inv.len() {
        t[inv[k]] = INV64;
        k += 1;
    }
    t[0x0f] = 0;
    t[0x26] = PFX;
    t[0x2e] = PFX;
    t[0x36] = PFX;
    t[0x3e] = PFX;
    t[0x60] = INV64;
    t[0x61] = INV64;
    t[0x62] = M | INV64;
    t[0x63] = M;
    t[0x64] = PFX;
    t[0x65] = PFX;
    t[0x66] = PFX;
    t[0x67] = PFX;
    t[0x68] = IZ;
    t[0x69] = M | IZ;
    t[0x6a] = I8;
    t[0x6b] = M | I8;
    i = 0x70;
    while i < 0x80 {
        t[i] = REL8;
        i += 1;
    }
    t[0x80] = M | I8;
    t[0x81] = M | IZ;
    t[0x82] = M | I8 | INV64;
    t[0x83] = M | I8;
    i = 0x84;
    while i < 0x90 {
        t[i] = M;
        i += 1;
    }
    t[0x9a] = PTR | INV64;
    t[0xa0] = MOFFS;
    t[0xa1] = MOFFS;
    t[0xa2] = MOFFS;
    t[0xa3] = MOFFS;
    t[0xa8] = I8;
    t[0xa9] = IZ;
    i = 0xb0;
    while i < 0xb8 {
        t[i] = I8;
        i += 1;
    }
    while i < 0xc0 {
        t[i] = IV;
        i += 1;
    }
    t[0xc0] = M | I8;
    t[0xc1] = M | I8;
    t[0xc2] = I16;
    t[0xc4] = M | INV64;
    t[0xc5] = M | INV64;
    t[0xc6] = M | I8;
    t[0xc7] = M | IZ;
    t[0xc8] = I16 | I8;
    t[0xca] = I16;
    t[0xcd] = I8;
    t[0xce] = INV64;
    t[0xd0] = M;
    t[0xd1] = M;
    t[0xd2] = M;
    t[0xd3] = M;
    t[0xd4] = I8 | INV64;
    t[0xd5] = I8 | INV64;
    t[0xd6] = INV64;
    i = 0xd8;
    while i < 0xe0 {
        t[i] = M;
        i += 1;
    }
    t[0xe0] = REL8;
    t[0xe1] = REL8;
    t[0xe2] = REL8;
    t[0xe3] = REL8;
    t[0xe4] = I8;
    t[0xe5] = I8;
    t[0xe6] = I8;
    t[0xe7] = I8;
    t[0xe8] = RELZ;
    t[0xe9] = RELZ;
    t[0xea] = PTR | INV64;
    t[0xeb] = REL8;
    t[0xf0] = PFX;
    t[0xf2] = PFX;
    t[0xf3] = PFX;
    t[0xf6] = M;
    t[0xf7] = M;
    t[0xfe] = M;
    t[0xff] = M;
    t
}

const fn two_byte() -> [u16; 256] {
    let mut t = [M; 256];
    let none = [
        0x05, 0x06, 0x07, 0x08, 0x09, 0x0b, 0x0e, 0x30, 0x31, 0x32, 0x33, 0x34, 0x35, 0x37, 0x77,
        0xa0, 0xa1, 0xa2, 0xa8, 0xa9, 0xaa, 0xc8, 0xc9, 0xca, 0xcb, 0xcc, 0xcd, 0xce, 0xcf,
    ];
    let mut k = 0;
    while k < none.len() {
        t[none[k]] = 0;
        k += 1;
    }
    let bad = [
        0x04, 0x0a, 0x0c, 0x24, 0x25, 0x26, 0x27, 0x36, 0x39, 0x3b, 0x3c, 0x3d, 0x3e, 0x3f, 0xa6,
        0xa7,
    ];
    k = 0;
    while k < bad.len() {
        t[bad[k]] = BAD;
        k += 1;
    }
    let mut i = 0x80;
    while i < 0x90 {
        t[i] = RELZ;
        i += 1;
    }
    let ib = [
        0x70, 0x71, 0x72, 0x73, 0xa4, 0xac, 0xba, 0xc2, 0xc4, 0xc5, 0xc6, 0x0f,
    ];
    k = 0;
    while k < ib.len() {
        t[ib[k]] = M | I8;
        k += 1;
    }
    t
}

static ONE: [u16; 256] = one_byte();
static TWO: [u16; 256] = two_byte();

/// Map-1 opcodes (0F xx) that carry an imm8 in VEX/EVEX form.
fn vex_map1_imm(op: u8) -> bool {
    matches!(op, 0x70..=0x73 | 0xc2 | 0xc4..=0xc6)
}

struct Cur<'a> {
    b: &'a [u8],
    p: usize,
}

impl Cur<'_> {
    fn u8(&mut self) -> Result<u8, Bad> {
        if self.p >= 15 {
            return Err(Bad::Invalid);
        }
        let v = *self.b.get(self.p).ok_or(Bad::Truncated)?;
        self.p += 1;
        Ok(v)
    }
    fn peek(&self) -> Option<u8> {
        self.b.get(self.p).copied()
    }
    fn imm(&mut self, n: usize) -> Result<i64, Bad> {
        let mut v: u64 = 0;
        for i in 0..n {
            v |= (self.u8()? as u64) << (8 * i);
        }
        Ok(match n {
            1 => v as u8 as i8 as i64,
            2 => v as u16 as i16 as i64,
            4 => v as u32 as i32 as i64,
            _ => v as i64,
        })
    }
}

/// Decode one instruction at `ip` (its address, for relative targets) from `bytes`.
pub fn decode(mode: Mode, bytes: &[u8], ip: u64) -> Result<Insn, Bad> {
    let x64 = mode == Mode::X64;
    let mut c = Cur { b: bytes, p: 0 };
    let (mut opsize16, mut addr_alt, mut rep, mut fsgs) = (false, false, 0u8, false);
    let mut rex = 0u8;
    let mut op;
    loop {
        op = c.u8()?;
        if ONE[op as usize] & PFX != 0 {
            match op {
                0x66 => opsize16 = true,
                0x67 => addr_alt = true,
                0xf2 | 0xf3 => rep = op,
                0x64 | 0x65 => fsgs = true,
                _ => {}
            }
            rex = 0;
            continue;
        }
        if x64 && (0x40..0x50).contains(&op) {
            rex = op;
            continue;
        }
        break;
    }
    let rex_w = rex & 8 != 0;
    let rex_r = (rex & 4) << 1;
    let rex_x = (rex & 2) << 2;
    let rex_b = (rex & 1) << 3;
    let mut ins = Insn {
        len: 0,
        flow: Flow::Seq,
        op: Op::Other,
        opsize: if rex_w {
            8
        } else if opsize16 {
            2
        } else {
            4
        },
        reg: 0,
        rm: Rm::None,
        imm: 0,
        target: None,
        cc: 0,
    };
    let zsize = if opsize16 && !rex_w { 2 } else { 4 };
    // VEX / EVEX / XOP: C4, C5 and 62 are those prefixes in 64-bit mode and, in 32-bit mode,
    // when the next byte has mod == 3 (otherwise LES, LDS, BOUND); 8F is XOP when the next
    // byte's map field is 8 or more (otherwise POP r/m).
    let vex_like = match op {
        0xc4 | 0xc5 | 0x62 => x64 || c.peek().is_some_and(|b| b >= 0xc0),
        0x8f => c.peek().is_some_and(|b| b & 0x1f >= 8),
        _ => false,
    };
    if vex_like {
        if rex != 0 || opsize16 || rep != 0 {
            return Err(Bad::Invalid);
        }
        // (imm bytes, has modrm)
        let (imm_n, has_modrm) = match op {
            0xc5 => {
                c.u8()?;
                let o = c.u8()?;
                (vex_map1_imm(o) as usize, o != 0x77)
            }
            0xc4 => {
                let p0 = c.u8()?;
                c.u8()?;
                let o = c.u8()?;
                match p0 & 0x1f {
                    1 => (vex_map1_imm(o) as usize, o != 0x77),
                    2 => (0, true),
                    3 => (1, true),
                    _ => return Err(Bad::Invalid),
                }
            }
            0x62 => {
                let p0 = c.u8()?;
                let p1 = c.u8()?;
                c.u8()?;
                if p1 & 4 == 0 {
                    return Err(Bad::Invalid);
                }
                let o = c.u8()?;
                match p0 & 7 {
                    1 => (vex_map1_imm(o) as usize, true),
                    2 | 5 | 6 => (0, true),
                    3 => (1, true),
                    _ => return Err(Bad::Invalid),
                }
            }
            _ => {
                let p0 = c.u8()?;
                c.u8()?;
                c.u8()?;
                match p0 & 0x1f {
                    8 => (1, true),
                    9 => (0, true),
                    10 => (4, true),
                    _ => return Err(Bad::Invalid),
                }
            }
        };
        if has_modrm {
            modrm(&mut c, x64, addr_alt, 0, 0, 0, &mut ins)?;
        }
        c.imm(imm_n)?;
        ins.len = c.p as u8;
        fix_rip(&mut ins, ip);
        return Ok(ins);
    }
    if op == 0x0f {
        let o2 = c.u8()?;
        match o2 {
            0x38 => {
                c.u8()?;
                modrm(&mut c, x64, addr_alt, rex_r, rex_x, rex_b, &mut ins)?;
            }
            0x3a => {
                c.u8()?;
                modrm(&mut c, x64, addr_alt, rex_r, rex_x, rex_b, &mut ins)?;
                c.imm(1)?;
            }
            _ => {
                let f = TWO[o2 as usize];
                if f & BAD != 0 {
                    return Err(Bad::Invalid);
                }
                if f & RELZ != 0 {
                    if opsize16 {
                        return Err(Bad::Invalid);
                    }
                    let d = c.imm(4)?;
                    ins.flow = Flow::Jcc;
                    ins.cc = o2 & 15;
                    ins.len = c.p as u8;
                    ins.target = Some(rel(ip, ins.len, d, x64));
                    return Ok(ins);
                }
                if (0x20..=0x23).contains(&o2) {
                    // MOV to/from control and debug registers: the ModRM is always a register form
                    let m = c.u8()?;
                    ins.reg = ((m >> 3) & 7) | rex_r;
                    ins.rm = Rm::Reg((m & 7) | rex_b);
                } else if f & M != 0 {
                    modrm(&mut c, x64, addr_alt, rex_r, rex_x, rex_b, &mut ins)?;
                }
                if f & I8 != 0 {
                    ins.imm = c.imm(1)?;
                }
                if o2 == 0x78 && (opsize16 || rep == 0xf2) {
                    // SSE4a EXTRQ / INSERTQ immediate forms: two imm8
                    c.imm(2)?;
                }
                match o2 {
                    0x0b | 0xb9 | 0xff => ins.flow = Flow::Stop,
                    0x05 | 0x34 => ins.flow = Flow::Sys,
                    0x07 | 0x35 | 0xaa => ins.flow = Flow::Ret,
                    0xb6 | 0xb7 => {
                        ins.op = Op::Movzx;
                        ins.opsize = o2 - 0xb5;
                    }
                    0xbe | 0xbf => {
                        ins.op = Op::Movsx;
                        ins.opsize = o2 - 0xbd;
                    }
                    0x0d | 0x18..=0x1f => ins.op = Op::Nop,
                    _ => {}
                }
            }
        }
        ins.len = c.p as u8;
        fix_rip(&mut ins, ip);
        return Ok(ins);
    }
    let f = ONE[op as usize];
    if f & BAD != 0 || (x64 && f & INV64 != 0) {
        return Err(Bad::Invalid);
    }
    if f & M != 0 {
        modrm(&mut c, x64, addr_alt, rex_r, rex_x, rex_b, &mut ins)?;
    }
    let g = ins.reg & 7;
    if matches!(op, 0xf6 | 0xf7) && g <= 1 {
        ins.imm = c.imm(if op == 0xf6 { 1 } else { zsize })?;
    }
    if f & I16 != 0 {
        ins.imm = c.imm(2)?;
    }
    if f & I8 != 0 {
        ins.imm = c.imm(1)?;
    }
    if f & IZ != 0 {
        ins.imm = c.imm(zsize)?;
    }
    if f & IV != 0 {
        ins.imm = c.imm(if rex_w {
            8
        } else if opsize16 {
            2
        } else {
            4
        })?;
    }
    if f & MOFFS != 0 {
        let n = match (x64, addr_alt) {
            (true, false) => 8,
            (true, true) | (false, false) => 4,
            (false, true) => 2,
        };
        c.imm(n)?;
    }
    if f & PTR != 0 {
        c.imm(if opsize16 { 4 } else { 6 })?;
        ins.flow = Flow::Stop;
    }
    if f & (REL8 | RELZ) != 0 {
        // a 16-bit operand size truncates the target to 16 bits: never compiler output
        if opsize16 && !x64 {
            return Err(Bad::Invalid);
        }
        let d = if f & REL8 != 0 {
            c.imm(1)?
        } else {
            if opsize16 {
                return Err(Bad::Invalid);
            }
            c.imm(4)?
        };
        ins.len = c.p as u8;
        ins.target = Some(rel(ip, ins.len, d, x64));
        ins.flow = match op {
            0x70..=0x7f => {
                ins.cc = op & 15;
                Flow::Jcc
            }
            0xe0..=0xe3 => {
                ins.cc = 16;
                Flow::Jcc
            }
            0xe8 => Flow::Call,
            _ => Flow::Jmp,
        };
        return Ok(ins);
    }
    ins.len = c.p as u8;
    match op {
        0x00..=0x3f if op & 7 <= 5 => {
            let alu = ALU[(op >> 3) as usize];
            if op & 1 == 0 {
                ins.opsize = 1;
            }
            ins.op = match op & 7 {
                0 | 1 => Op::AluRmReg(alu),
                2 | 3 => Op::AluRegRm(alu),
                _ => {
                    ins.rm = Rm::Reg(RAX);
                    Op::AluRmImm(alu)
                }
            };
        }
        0x50..=0x57 => {
            ins.op = Op::Push;
            ins.rm = Rm::Reg((op & 7) | rex_b);
        }
        0x58..=0x5f => {
            ins.op = Op::Pop;
            ins.rm = Rm::Reg((op & 7) | rex_b);
        }
        0x63 if x64 => ins.op = Op::Movsxd,
        0x80..=0x83 => {
            ins.op = Op::AluRmImm(ALU[g as usize]);
            if op == 0x80 || op == 0x82 {
                ins.opsize = 1;
            }
        }
        0x84 | 0x85 | 0xa8 | 0xa9 => ins.op = Op::Test,
        0x88 | 0x89 => {
            ins.op = Op::Store;
            if op == 0x88 {
                ins.opsize = 1;
            }
            // a register-to-register store is a move: normalise to reg <- rm
            if let Rm::Reg(dst) = ins.rm {
                ins.op = Op::Mov;
                ins.rm = Rm::Reg(ins.reg);
                ins.reg = dst;
            }
        }
        0x8a | 0x8b => {
            ins.op = Op::Mov;
            if op == 0x8a {
                ins.opsize = 1;
            }
        }
        0x8d => ins.op = Op::Lea,
        0x8f if g == 0 => ins.op = Op::Pop,
        0x90 if rex_b == 0 => ins.op = Op::Nop,
        0x98 => ins.op = Op::Cdqe,
        0xb0..=0xbf => {
            ins.op = Op::MovImm;
            ins.rm = Rm::Reg((op & 7) | rex_b);
            if op < 0xb8 {
                ins.opsize = 1;
            }
        }
        0xc6 | 0xc7 if g == 0 => {
            ins.op = Op::MovImm;
            if op == 0xc6 {
                ins.opsize = 1;
            }
        }
        0xc7 if ins.rm == Rm::Reg(0) && g == 7 => {
            // XBEGIN rel32 (C7 F8): the abort path is a branch target
            ins.flow = Flow::Jcc;
            ins.cc = 16;
            ins.target = Some(rel(ip, ins.len, ins.imm, x64));
        }
        0xc0 | 0xc1 | 0xd0 | 0xd1 => {
            ins.op = Op::Shift;
            if op >= 0xd0 {
                ins.imm = 1;
            }
        }
        0xf6 | 0xf7 if g <= 1 => ins.op = Op::Test,
        0xc2 | 0xc3 | 0xca | 0xcb | 0xcf => ins.flow = Flow::Ret,
        0xcc | 0xf4 => ins.flow = Flow::Stop,
        0xcd => {
            ins.flow = if ins.imm as u8 == 0x29 {
                Flow::Stop
            } else {
                Flow::Sys
            }
        }
        0xff => match g {
            2 => ins.flow = Flow::CallInd,
            4 => ins.flow = Flow::JmpInd,
            3 | 5 => ins.flow = Flow::Stop,
            7 => return Err(Bad::Invalid),
            _ => {}
        },
        0xfe if g >= 2 => return Err(Bad::Invalid),
        _ => {}
    }
    if let Rm::Mem(m) = &mut ins.rm {
        m.seg_fs_gs = fsgs;
    }
    fix_rip(&mut ins, ip);
    Ok(ins)
}

fn rel(ip: u64, len: u8, d: i64, x64: bool) -> u64 {
    let t = ip.wrapping_add(len as u64).wrapping_add(d as u64);
    if x64 { t } else { t & 0xffff_ffff }
}

/// A RIP-relative operand's address is relative to the end of the instruction (known only now).
fn fix_rip(ins: &mut Insn, ip: u64) {
    if let Rm::Mem(m) = &ins.rm
        && m.base == Some(RIP)
        && ins.target.is_none()
    {
        ins.target = Some(ip.wrapping_add(ins.len as u64).wrapping_add(m.disp as u64));
    }
}

fn modrm(
    c: &mut Cur<'_>,
    x64: bool,
    addr_alt: bool,
    rex_r: u8,
    rex_x: u8,
    rex_b: u8,
    ins: &mut Insn,
) -> Result<(), Bad> {
    let m = c.u8()?;
    let (md, reg, rm) = (m >> 6, (m >> 3) & 7, m & 7);
    ins.reg = reg | rex_r;
    if md == 3 {
        ins.rm = Rm::Reg(rm | rex_b);
        return Ok(());
    }
    let mut mem = Mem {
        base: None,
        index: None,
        scale: 1,
        disp: 0,
        seg_fs_gs: false,
    };
    if !x64 && addr_alt {
        // 16-bit addressing: never an image address the slicer follows (base 0xff = opaque)
        let n = match (md, rm) {
            (0, 6) | (2, _) => 2,
            (1, _) => 1,
            _ => 0,
        };
        c.imm(n)?;
        mem.base = Some(0xff);
        ins.rm = Rm::Mem(mem);
        return Ok(());
    }
    let mut disp_n = match md {
        1 => 1,
        2 => 4,
        _ => 0,
    };
    if rm == 4 {
        let sib = c.u8()?;
        let (ss, idx, base) = (sib >> 6, ((sib >> 3) & 7) | rex_x, sib & 7);
        mem.scale = 1 << ss;
        if idx != 4 {
            mem.index = Some(idx);
        }
        if base == 5 && md == 0 {
            disp_n = 4;
        } else {
            mem.base = Some(base | rex_b);
        }
    } else if rm == 5 && md == 0 {
        disp_n = 4;
        if x64 {
            mem.base = Some(if addr_alt { 0xff } else { RIP });
        }
    } else {
        mem.base = Some(rm | rex_b);
    }
    mem.disp = c.imm(disp_n)?;
    if !x64 {
        mem.disp = mem.disp as u32 as i64;
    }
    ins.rm = Rm::Mem(mem);
    Ok(())
}

/// The general-purpose registers `ins` may write (bit i = register i), for the slicer.
/// Conservative: an unmodelled instruction writes all of them.
pub fn writes(ins: &Insn) -> u32 {
    let w = writes_full(ins);
    // byte registers 4..7 without REX are AH, CH, DH, BH: count them as RAX..RBX too
    if ins.opsize == 1 && w != u32::MAX {
        w | ((w >> 4) & 0xf)
    } else {
        w
    }
}

fn writes_full(ins: &Insn) -> u32 {
    let rm_reg = |rm: Rm| match rm {
        Rm::Reg(r) => 1u32 << r,
        _ => 0,
    };
    match ins.op {
        Op::AluRegRm(Alu::Cmp) | Op::AluRmReg(Alu::Cmp) | Op::AluRmImm(Alu::Cmp) => 0,
        Op::Test | Op::Nop => 0,
        Op::Mov | Op::Movsxd | Op::Movzx | Op::Movsx | Op::Lea | Op::AluRegRm(_) => 1 << ins.reg,
        Op::Store | Op::AluRmReg(_) | Op::AluRmImm(_) | Op::MovImm | Op::Shift => rm_reg(ins.rm),
        Op::Cdqe => 1 << RAX,
        Op::Push => 1 << RSP,
        Op::Pop => (1 << RSP) | rm_reg(ins.rm),
        Op::Other => match ins.flow {
            Flow::Jmp | Flow::Jcc => 0,
            _ => u32::MAX,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d64(b: &[u8]) -> Insn {
        decode(Mode::X64, b, 0x1000).unwrap()
    }
    fn d32(b: &[u8]) -> Insn {
        decode(Mode::X86, b, 0x1000).unwrap()
    }

    #[test]
    fn lengths_and_flow() {
        assert_eq!(d64(&[0xc3]).flow, Flow::Ret);
        let j = d64(&[0xe9, 0x10, 0, 0, 0]);
        assert_eq!((j.len, j.flow, j.target), (5, Flow::Jmp, Some(0x1015)));
        let j = d64(&[0x74, 0xfe]);
        assert_eq!(
            (j.len, j.flow, j.target, j.cc),
            (2, Flow::Jcc, Some(0x1000), 4)
        );
        let j = d64(&[0x0f, 0x87, 0, 1, 0, 0]);
        assert_eq!(
            (j.len, j.flow, j.target, j.cc),
            (6, Flow::Jcc, Some(0x1106), 7)
        );
        assert_eq!(d64(&[0x48, 0xb8, 1, 2, 3, 4, 5, 6, 7, 8]).len, 10);
        assert_eq!(d32(&[0xb8, 1, 2, 3, 4]).len, 5);
        assert_eq!(d64(&[0x66, 0xb8, 1, 2]).len, 4);
        let l = d64(&[0x48, 0x8d, 0x15, 0, 1, 0, 0]);
        assert_eq!(
            (l.len, l.op, l.reg, l.target),
            (7, Op::Lea, RDX, Some(0x1107))
        );
        let j = d32(&[0xff, 0x24, 0x85, 0, 0x10, 0x40, 0]);
        assert_eq!(j.flow, Flow::JmpInd);
        assert_eq!(
            j.rm,
            Rm::Mem(Mem {
                base: None,
                index: Some(0),
                scale: 4,
                disp: 0x401000,
                seg_fs_gs: false
            })
        );
        let m = d64(&[0x48, 0x63, 0x04, 0x82]);
        assert_eq!((m.len, m.op, m.reg), (4, Op::Movsxd, RAX));
        assert_eq!(d64(&[0xc5, 0xf8, 0x77]).len, 3);
        assert_eq!(d64(&[0xc5, 0xfd, 0xef, 0xc0]).len, 4);
        assert_eq!(d64(&[0xc5, 0xf9, 0x70, 0xc1, 0x1b]).len, 5);
        assert_eq!(d32(&[0xc4, 0x06]).len, 2);
        assert_eq!(d64(&[0xcd, 0x29]).flow, Flow::Stop);
        assert_eq!(d64(&[0x0f, 0x0b]).flow, Flow::Stop);
        assert_eq!(d64(&[0xf7, 0xc0, 1, 2, 3, 4]).len, 6);
        assert_eq!(d64(&[0xf6, 0x00, 1]).len, 3);
        assert_eq!(decode(Mode::X64, &[0x66; 16], 0), Err(Bad::Invalid));
        assert_eq!(decode(Mode::X64, &[0x0f], 0), Err(Bad::Truncated));
        assert_eq!(decode(Mode::X64, &[0x06], 0), Err(Bad::Invalid));
        assert_eq!(d32(&[0x06]).len, 1);
    }

    #[test]
    fn writes_model() {
        // mov eax, ecx writes rax only; cmp writes nothing; call writes everything
        assert_eq!(writes(&d64(&[0x8b, 0xc1])), 1);
        assert_eq!(writes(&d64(&[0x83, 0xf8, 0x09])), 0);
        assert_eq!(writes(&d64(&[0xe8, 0, 0, 0, 0])), u32::MAX);
        // add rax, rdx (48 01 d0) writes rax
        assert_eq!(writes(&d64(&[0x48, 0x01, 0xd0])), 1);
    }
}

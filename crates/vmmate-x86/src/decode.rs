//! x86 instruction decoder for the supported subset: 64-bit mode ([`decode`]) and 32-bit
//! protected mode with flat segments ([`decode32`], i386 WoW64 guests).
//!
//! In 32-bit mode there is no REX (0x40..0x4F are INC/DEC), stack and branch operands default to
//! 32 bits, every memory operand uses 32-bit address arithmetic (`Mem::addr32`), modrm
//! `[disp32]` is absolute rather than RIP-relative, and branch targets wrap at 4 GB. Segment
//! registers are the flat WoW64 ones: pushes and reads of CS/DS/ES/SS/GS give their selector
//! values ([`SEL_CS`] etc.), loads of them are ignored, FS is the TEB32 base.
//!
//! Output is a compact [`Inst`]: one mnemonic-level [`Op`], up to three operands in Intel order
//! (destination first), operand size, condition code and resolved branch target. RIP-relative
//! memory operands are resolved to absolute addresses at decode time. Unsupported encodings
//! return [`DecodeError::Unsupported`] so callers can fall back (the JIT ends the block, the
//! interpreter raises #UD to the guest).
//!
//! Written from the Intel SDM vol. 2 opcode maps (Appendix A); no third-party decoder code.

mod sse4;
mod vex;

/// Register number marking "no base/index" in [`Mem`].
pub const NO_REG: u8 = 0xff;
/// [`Op::Nop`]'s size for a prefetch: PREFETCHNTA, T0, T1, T2 (0F 18 /0-3), PREFETCHW and
/// PREFETCHWT1 (0F 0D /1, /2).
pub const PF_NTA: u8 = 1;
pub const PF_T0: u8 = 2;
pub const PF_T1: u8 = 3;
pub const PF_T2: u8 = 4;
pub const PF_W: u8 = 5;
/// Base register value marking RIP-relative addressing during decoding.
const RIP_BASE: u8 = 0xfe;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Seg {
    None,
    Fs,
    Gs,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mem {
    pub base: u8,
    pub index: u8,
    /// log2 of the scale (0..3).
    pub scale: u8,
    pub disp: i64,
    pub seg: Seg,
    /// Access size in bytes (1, 2, 4, 8, 16; 0 for LEA).
    pub size: u8,
    /// 0x67 prefix: 32-bit address computation.
    pub addr32: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Operand {
    None,
    /// General purpose register `num` (0..15) accessed with `size` bytes.
    Gpr {
        num: u8,
        size: u8,
    },
    /// AH, CH, DH, BH (num 0..3: bits 8..15 of RAX..RBX).
    High8(u8),
    Xmm(u8),
    /// MMX register MM0..MM7: the 64-bit significand of x87 physical register R0..R7
    /// ([`crate::mmx`]).
    Mmx(u8),
    Mem(Mem),
    Imm(i64),
}

/// Floating point arithmetic kinds (SSE 0F 51..5F).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FpOp {
    Add,
    Sub,
    Mul,
    Div,
    Min,
    Max,
    Sqrt,
    /// RCPPS/RCPSS and RSQRTPS/RSQRTSS (single precision only; see interp::f32_op).
    Rcp,
    Rsqrt,
}

/// SSE element type: packed single/double, scalar single/double.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FpTy {
    Ps,
    Pd,
    Ss,
    Sd,
}

/// SSE3 and SSSE3 operations (xmm forms; the SSSE3 integer ones also have MMX forms, with
/// [`Operand::Mmx`] operands).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Vx {
    // SSE3
    Movddup,
    Movsldup,
    Movshdup,
    AddsubPs,
    AddsubPd,
    HaddPs,
    HaddPd,
    HsubPs,
    HsubPd,
    Lddqu,
    // SSSE3
    Pshufb,
    Phaddw,
    Phaddd,
    Phaddsw,
    Pmaddubsw,
    Phsubw,
    Phsubd,
    Phsubsw,
    Psignb,
    Psignw,
    Psignd,
    Pmulhrsw,
    Pabsb,
    Pabsw,
    Pabsd,
    /// PALIGNR with the byte shift in `ops[2]`.
    Palignr,
    /// PCLMULQDQ (66 0F 3A 44 /r ib; VEX VPCLMULQDQ): the carry-less product of one qword of
    /// the destination (imm bit 0) and one of the source (imm bit 4), 128 bits.
    Pclmulqdq,
    /// AESENC / AESENCLAST / AESDEC / AESDECLAST (66 0F 38 DC-DF; VEX VAES*, per 128-bit lane):
    /// one round on the destination's (VEX: vvvv's) state with the r/m operand as round key.
    Aesenc,
    Aesenclast,
    Aesdec,
    Aesdeclast,
    /// AESIMC (66 0F 38 DB; VEX.128 VAESIMC): InvMixColumns of the r/m operand.
    Aesimc,
    /// AESKEYGENASSIST (66 0F 3A DF ib; VEX.128): the key-expansion words of the r/m operand.
    Aeskeygenassist,
}

/// MMX conversions between packed integers and SSE floats (CVTPI2PS/PD, CVT(T)PS2PI,
/// CVT(T)PD2PI); `bool`: truncate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CvtPi {
    Pi2Ps,
    Pi2Pd,
    Ps2Pi(bool),
    Pd2Pi(bool),
}

/// SSE4.1/SSE4.2 and AVX2 packed-integer operations on 128-bit lanes with no SSE2 form
/// (`Op::P4`): dest = op(dest, src), or op(vreg, src) when VEX-encoded. The `u8` is the lane
/// width in bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum P4 {
    /// PMINSB/PMINSD, PMAXSB/PMAXSD (signed) and PMINUW/PMINUD, PMAXUW/PMAXUD (unsigned).
    MinS(u8),
    MaxS(u8),
    MinU(u8),
    MaxU(u8),
    /// PMULLD.
    MulLo32,
    /// PMULDQ: the signed low dwords of each qword, multiplied to 64 bits.
    MulDq,
    /// PCMPEQQ, PCMPGTQ (SSE4.2).
    CmpEq64,
    CmpGt64,
    /// PACKUSDW.
    PackUs32,
    /// AVX2 VPSLLVD/Q, VPSRLVD/Q, VPSRAVD: each lane shifted by the source's same lane.
    ShlE(u8),
    ShrE(u8),
    SarE(u8),
}

/// FMA3 operation kinds (`Op::Fma`): with the product p = a * b of the order's operands and
/// the addend c, MADD p + c, MSUB p - c, NMADD -p + c, NMSUB -p - c; MADDSUB adds in odd
/// lanes and subtracts in even ones, MSUBADD the other way round. One rounding.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FmaK {
    Madd,
    Msub,
    Nmadd,
    Nmsub,
    Maddsub,
    Msubadd,
}

/// SSE2 packed-integer operations; the `u8` is the lane width in bytes. With
/// [`Operand::Mmx`] operands (size 8) they are the MMX forms.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pi {
    Add(u8),
    Sub(u8),
    AddSat(u8, bool),
    SubSat(u8, bool),
    CmpEq(u8),
    CmpGt(u8),
    MulLo16,
    MulHi16(bool),
    MulUdq,
    Maddwd,
    MinU8,
    MaxU8,
    MinS16,
    MaxS16,
    Avg(u8),
    Sadbw,
    UnpackLo(u8),
    UnpackHi(u8),
    PackSs(u8),
    PackUs16,
    And,
    AndN,
    Or,
    Xor,
    /// Shift lanes by the low 64 bits of the source operand (xmm/m128).
    ShlV(u8),
    ShrV(u8),
    SarV(u8),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Op {
    // data movement
    Mov,
    Movzx,
    Movsx,
    Movsxd,
    Lea,
    Xchg,
    Bswap,
    Cmov,
    Setcc,
    Push,
    Pop,
    Leave,
    Cbw,
    Cwd,
    /// XLAT: AL = [rBX + AL] (`ops[0]` is the memory operand with base rBX, segment).
    Xlat,
    /// ENTER imm16, imm8 (`ops[0]` frame size, `ops[1]` nesting level).
    Enter,
    /// PUSHA/PUSHAD, POPA/POPAD (32-bit mode).
    Pusha,
    Popa,
    /// BCD adjusts (32-bit mode); AAM/AAD carry their base as `ops[0]`.
    Daa,
    Das,
    Aaa,
    Aas,
    Aam,
    Aad,
    // ALU
    Add,
    Or,
    Adc,
    Sbb,
    And,
    Sub,
    Xor,
    Cmp,
    Test,
    Inc,
    Dec,
    Neg,
    Not,
    Mul,
    Imul1,
    Imul,
    Div,
    Idiv,
    Shl,
    Shr,
    Sar,
    Rol,
    Ror,
    Rcl,
    Rcr,
    Shld,
    Shrd,
    Bt,
    Bts,
    Btr,
    Btc,
    Bsf,
    Bsr,
    Tzcnt,
    Lzcnt,
    Popcnt,
    Cmpxchg,
    Xadd,
    // flags
    Clc,
    Stc,
    Cmc,
    Cld,
    Std,
    Lahf,
    Sahf,
    Pushf,
    Popf,
    // control flow
    Jcc,
    Jmp,
    JmpInd,
    Call,
    CallInd,
    Ret,
    Loop,
    Loope,
    Loopne,
    Jrcxz,
    // string
    Movs,
    Stos,
    Lods,
    Cmps,
    Scas,
    // misc
    /// NOP; with a memory operand (size [`PF_NTA`] .. [`PF_W`]) a prefetch hint: never an
    /// access and never a fault.
    Nop,
    /// CLFLUSH / CLFLUSHOPT m8 (NP / 66 0F AE /7): the line holding the address. Caches are
    /// coherent here; the JIT's helper drops translations of that line when its page is no
    /// longer write-tracked (smc::given_up: a JIT's writes there do not fault), as HotSpot's
    /// x64 instruction-cache stub flushes each line it patched.
    Clflush,
    Pause,
    Fence,
    Int3,
    Int,
    Ud2,
    Hlt,
    /// Far RET (CB, CA iw): ops[0] Imm(bytes to release after CS), size = the offset's size
    /// (and the CS slot's). A far transfer may switch a WoW64 thread between 32- and 64-bit
    /// code (CS 0x23 / 0x33: "Heaven's gate").
    Retf,
    /// Far JMP: ops[0], ops[1] = Imm(offset), Imm(selector) (EA ptr16:32, 32-bit code), or
    /// ops[0] = the m16:32/m16:64 pointer in memory (FF /5); size = the offset's size.
    FarJmp,
    /// Far CALL (9A ptr16:32, FF /3): as [`Op::FarJmp`], pushing CS then the return offset.
    FarCall,
    /// Load a segment register (MOV Sreg, r/m16; POP Sreg): ops[0] the selector (for POP, the
    /// stack slot), ops[1] Imm(sreg number: ES 0, CS 1, SS 2, DS 3, FS 4, GS 5), ops[2] Imm(the
    /// bytes POP moves RSP by, 0 for MOV). Segments are flat: the load itself is ignored, but a
    /// selector Windows' GDT does not hold faults (#GP: an access violation, ntdll:exception
    /// test_prot_fault's invalid-selector entries).
    LoadSeg,
    Cpuid,
    Rdtsc,
    /// ICEBP / INT1 (F1): a #DB trap after the instruction (STATUS_SINGLE_STEP, RIP past it).
    Icebp,
    /// SALC (D6, 32-bit code only; undocumented, on every x86 CPU): AL = 0xFF when CF is set,
    /// else 0. No flag changes.
    Salc,
    /// INTO (CE, 32-bit code only): #OF when OF is set, a trap (EIP past the instruction).
    Into,
    /// BOUND r16/r32, m16&16/m32&32 (62 /r, 32-bit code only): ops[0] the signed index,
    /// ops[1] the lower bound in memory (the upper one follows it); #BR when the index is
    /// outside [lower, upper].
    Bound,
    /// LAR (0F 02) / LSL (0F 03) r, r/m16: ops[0] the destination, ops[1] the selector.
    Lar,
    Lsl,
    /// VERR (false) / VERW (true) r/m16 (0F 00 /4, /5): ZF only.
    Verr(bool),
    /// RDTSCP (0F 01 F9): RDTSC, and ECX = TSC_AUX (the executing CPU's number).
    Rdtscp,
    /// SGDT (false) / SIDT (true) m (0F 01 /0, /1): the GDTR / IDTR as user mode reads them on
    /// Windows x64 (interp::GDTR, interp::IDTR): the limit, then the base, 6 bytes in 32-bit
    /// code and 10 in 64-bit code whatever the operand size.
    Sdt(bool),
    /// SMSW r16/r32/r64, m16 (0F 01 /4): CR0 (interp::CR0); its low 16 bits to memory or a
    /// 16-bit register.
    Smsw,
    /// SLDT (false) / STR (true) r16/r32/r64, m16 (0F 00 /0, /1): the LDT selector
    /// (interp::LDTR) / the task register (interp::TR), zero-extended into a wider register.
    Ssel(bool),
    /// RDRAND (false) / RDSEED (true) r16/32/64 (0F C7 /6, /7, register forms): CF = 1.
    Rdrand(bool),
    /// ADCX (false: 66 0F 38 F6, CF chain) / ADOX (true: F3 0F 38 F6, OF chain) r32/64, r/m.
    Adx(bool),
    /// FWAIT (9B): delivers a pending unmasked x87 exception (#MF) when `CpuState::fpx` is on
    /// ([`crate::fpx`]); a no-op otherwise, as before it had its own operation.
    Fwait,
    /// x87 control/status subset (no x87 arithmetic yet).
    Fninit,
    Fnclex,
    Fldcw,
    Fnstcw,
    Fnstsw,
    /// Any other x87 instruction (D8..DF escapes): `(escape & 7) << 8 | modrm`; the memory
    /// operand, if any, is `ops[0]` (see [`crate::x87`]).
    X87(u16),
    Syscall,
    // SSE / SSE2
    /// 128-bit move; `aligned` faults on misaligned memory.
    MovX {
        aligned: bool,
    },
    Movss,
    Movsd,
    /// MOVD/MOVQ between xmm and gpr/mem (size 4 or 8); to xmm zero-extends.
    MovdQ,
    /// MOVQ xmm, xmm/m64 (zero upper) and MOVQ m64, xmm.
    MovqX,
    /// MOVLPS/MOVLPD (64-bit low half load/store), MOVHLPS for reg form.
    MovLo,
    /// MOVHPS/MOVHPD, MOVLHPS for reg form.
    MovHi,
    Movhlps,
    Movlhps,
    Fp(FpOp, FpTy),
    Pi(Pi),
    Pshufd,
    Pshufhw,
    Pshuflw,
    /// Shift by immediate: kind 0 = srl, 1 = sra, 2 = sll, 3 = srldq (bytes), 4 = slldq (bytes).
    PshiftImm(u8, u8),
    Pmovmskb,
    /// CMPXCHG8B m64 (size 8) / CMPXCHG16B m128 (size 16, REX.W)
    Cmpxchg8b16,
    /// PINSRW xmm, r32/m16, imm8 / PEXTRW r32, xmm, imm8 (SSE2)
    Pinsrw,
    Pextrw,
    Movmsk(bool),
    Shufps,
    Shufpd,
    Unpcklps,
    Unpckhps,
    Unpcklpd,
    Unpckhpd,
    /// CVTSI2SS/SD: `true` for double.
    Cvtsi2f(bool),
    /// CVT(T)SS/SD2SI: (double, truncate).
    Cvtf2si(bool, bool),
    Cvtss2sd,
    Cvtsd2ss,
    Cvtdq2ps,
    Cvtps2dq(bool),
    Cvtdq2pd,
    Cvtpd2dq(bool),
    Cvtps2pd,
    Cvtpd2ps,
    /// (U)COMISS/SD: (double, signalling: COMIS raises IE for any NaN, UCOMIS for SNaNs).
    Comi(bool, bool),
    /// CMPPS/PD/SS/SD with the predicate immediate.
    Cmpf(FpTy),
    Ldmxcsr,
    Stmxcsr,
    /// SSE3/SSSE3 (xmm destination, xmm/m128 source; MOVDDUP reads m64).
    Vx(Vx),
    /// FXSAVE/FXRSTOR m512 (x87, MXCSR and XMM state).
    Fxsave,
    Fxrstor,
    // MMX (crate::mmx). The SSE2 forms with `Operand::Mmx` operands are MMX too: `Pi`,
    // `PshiftImm`, `MovdQ` (MOVD/MOVQ mm, r/m), `MovqX` (MOVQ mm, mm/m64, MOVNTQ, MOVQ2DQ,
    // MOVDQ2Q), `Pinsrw`, `Pextrw`, `Pmovmskb`, `Vx` (SSSE3).
    /// EMMS (0F 77) and AMD's FEMMS (0F 0E): every x87 register empty.
    Emms,
    /// PSHUFW mm, mm/m64, imm8.
    Pshufw,
    /// MASKMOVQ mm1, mm2: the bytes of mm1 whose mm2 byte has bit 7 set, stored to [rDI]
    /// (`ops[2]`, the implicit memory operand).
    Maskmovq,
    /// MASKMOVDQU xmm1, xmm2 (66 0F F7): the bytes of xmm1 whose xmm2 byte has bit 7 set, stored
    /// to [rDI] (`ops[2]`, the implicit memory operand; no alignment requirement). Also
    /// VMASKMOVDQU (VEX.128.66.0F F7), decoded with `vex = 0`: it writes no register.
    Maskmovdqu,
    Cvtpi(CvtPi),
    // ---- SSE4.1 / SSE4.2 (legacy and VEX forms; crate::interp::sse4) ----
    P4(P4),
    /// PMOVSX/PMOVZX: the low lanes of the source (`from` bytes each) sign- or zero-extended
    /// to `to` bytes.
    Pmovx {
        signed: bool,
        from: u8,
        to: u8,
    },
    /// PTEST (0), VTESTPS (4), VTESTPD (8): ZF = (dest & src) == 0, CF = (!dest & src) == 0
    /// over all bits (PTEST) or the lanes' sign bits.
    Ptest(u8),
    /// BLENDPS/VPBLENDD (4), BLENDPD (8), PBLENDW (2) with the lane mask in `ops[2]`.
    Blend(u8),
    /// PBLENDVB (1), BLENDVPS (4), BLENDVPD (8): the mask's lanes' top bits pick the source;
    /// legacy forms take the mask from XMM0, VEX forms from `ops[2]` (an Xmm).
    Blendv(u8),
    /// ROUNDPS/PD/SS/SD with the mode in `ops[2]`.
    Round(FpTy),
    /// DPPS (false) / DPPD (true) with the mask in `ops[2]`.
    Dp(bool),
    Mpsadbw,
    Phminposuw,
    Insertps,
    /// EXTRACTPS r/m32, xmm, imm8.
    Extractps,
    /// PEXTRB/W/D/Q r/m, xmm, imm8 (lane bytes); the memory form of PEXTRW too.
    Pextr(u8),
    /// PINSRB/D/Q xmm, r/m, imm8 (lane bytes).
    Pinsr(u8),
    /// PCMPESTRI (0), PCMPESTRM (1), PCMPISTRI (2), PCMPISTRM (3) with the control in `ops[2]`.
    Pcmpstr(u8),
    /// CRC32 r32/r64, r/m (`size` = the source's size; `ops[0]`'s size is the destination's).
    Crc32,
    /// MOVBE r, m / m, r.
    Movbe,
    /// XGETBV (ECX selects the register).
    Xgetbv,
    /// XSAVE (0), XSAVEOPT (1), XSAVEC (2) m (EDX:EAX: the requested components).
    Xsave(u8),
    Xrstor,
    // ---- AVX / AVX2 / FMA / F16C (VEX only; crate::interp::avx) ----
    /// VZEROUPPER (false) / VZEROALL (true).
    Vzero(bool),
    /// VBROADCASTSS/SD/F128, VPBROADCASTB/W/D/Q, VBROADCASTI128: the source's low element of
    /// this many bytes into every element.
    Vbcast(u8),
    /// VINSERTF128/VINSERTI128: vreg with the 128-bit lane `ops[2] & 1` replaced by `ops[1]`.
    Vins128,
    /// VEXTRACTF128/VEXTRACTI128: lane `ops[2] & 1` of `ops[1]` to `ops[0]` (xmm/m128).
    Vext128,
    /// VPERM2F128/VPERM2I128 with the selector in `ops[2]`.
    Vperm2,
    /// VPERMILPS (4) / VPERMILPD (8): by `ops[2]` (imm, from `ops[1]`) or by the lanes of
    /// `ops[1]` (variable, from vreg).
    Vpermil(u8),
    /// VPERMD/VPERMPS (4: the indices in vreg, the data in `ops[1]`), VPERMQ/VPERMPD (8: by
    /// the immediate in `ops[2]`).
    Vperm(u8),
    /// VMASKMOVPS/PD, VPMASKMOVD/Q (element bytes; the mask in vreg): a load (`ops[1]` memory)
    /// or a store (`ops[0]` memory).
    Vmaskmov(u8),
    /// VGATHER/VPGATHER: `ops[1]` is a VSIB memory operand whose `index` is a vector register;
    /// the mask (and its write-back) is vreg. Index and element widths in bytes.
    Vgather {
        idx: u8,
        elem: u8,
    },
    /// FMA3 (kind, operand order 132 / 213 / 231, element type).
    Fma(FmaK, u8, FpTy),
    /// VCVTPH2PS, VCVTPS2PH (rounding control in `ops[2]`).
    Cvtph2ps,
    Cvtps2ph,
    // ---- BMI1 / BMI2 (VEX-encoded general-purpose instructions) ----
    /// ANDN r, vreg, r/m.
    Andn,
    /// BEXTR r, r/m, vreg.
    Bextr,
    /// BLSR (1), BLSMSK (2), BLSI (3): vreg = f(r/m).
    Blsx(u8),
    /// BZHI r, r/m, vreg.
    Bzhi,
    /// PDEP / PEXT r, vreg, r/m.
    Pdep,
    Pext,
    /// MULX hi(`ops[0]`), lo(vreg), r/m: RDX * r/m, flags untouched.
    Mulx,
    /// RORX r, r/m, imm8.
    Rorx,
    /// SARX (0), SHLX (1), SHRX (2) r, r/m, vreg.
    Shx(u8),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rep {
    None,
    Rep,
    Repne,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Inst {
    pub op: Op,
    pub len: u8,
    /// Operand size in bytes (1, 2, 4, 8; 16 for full-xmm ops).
    pub size: u8,
    pub ops: [Operand; 3],
    pub cc: u8,
    pub rep: Rep,
    pub lock: bool,
    /// Absolute target of relative branches.
    pub target: u64,
    /// VEX encoding: 0 = legacy, 1 = VEX.128 (writes zero the destination's upper YMM half),
    /// 2 = VEX.256. A VEX form of a legacy SSE operation computes, in each 128-bit lane, what
    /// the legacy form computes with `vreg`'s lane as its destination operand's old value.
    pub vex: u8,
    /// VEX.vvvv: the extra register operand (0..15; 0 where the form has none).
    pub vreg: u8,
    /// A memory operand was RIP-relative (its `disp` now holds the absolute address, as an
    /// absolute `[disp32]` or moffs form would): the address moves with the code (x86-tso-cache.md).
    pub riprel: bool,
    /// A string instruction (MOVS, STOS, LODS, CMPS, SCAS) with the address-size prefix: its
    /// pointers and its REP count are the narrower registers, SI, DI and CX in 32-bit code,
    /// ESI, EDI and ECX in 64-bit code.
    pub addr_ovr: bool,
    /// A string instruction with a DS:rSI source (MOVS, CMPS, LODS) under an FS or GS
    /// override: the segment whose base is added to the source address (after the pointer's
    /// truncation with `addr_ovr`). The ES:rDI side takes no override; `Seg::None` in every
    /// other instruction, whose memory operands carry their own segment.
    pub seg: Seg,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecodeError {
    Truncated,
    /// The opcode bytes that are not supported (first up to 4).
    Unsupported([u8; 4]),
}

/// Upper bound of an x86 instruction's length.
pub const MAX_LEN: usize = 15;

/// Selector values a 32-bit WoW64 thread sees (Windows on x64/ARM64).
pub const SEL_CS: i64 = 0x23;
pub const SEL_DS: i64 = 0x2b;
pub const SEL_FS: i64 = 0x53;
/// Selector values a 64-bit thread sees (Windows x64): CS 0x33, FS 0x53; SS/DS/ES/GS are
/// [`SEL_DS`] (0x2b).
pub const SEL64_CS: i64 = 0x33;
pub const SEL64_FS: i64 = 0x53;

struct D<'a> {
    b: &'a [u8],
    p: usize,
    /// 32-bit protected mode (i386 guest).
    m32: bool,
    op16: bool,
    addr32: bool,
    /// 32-bit mode with 0x67: 16-bit addressing. Its absolute forms are decoded (`[disp16]`,
    /// a 16-bit moffs: some 32-bit runtimes read the TEB's TLS pointer that way:
    /// `mov` with 0x67), and the instructions whose implicit
    /// registers it narrows: JCXZ and LOOP (CX), the string instructions (SI, DI, CX);
    /// `addr16_used` records that one was.
    addr16: bool,
    addr16_used: bool,
    rep: u8,
    lock: bool,
    seg: Seg,
    rex: u8,
    /// SSE mandatory prefix: 0, 0x66, 0xF2 or 0xF3.
    mand: u8,
    start: usize,
}

type R<T> = Result<T, DecodeError>;

fn unsup(b: &[u8], from: usize) -> DecodeError {
    let mut o = [0u8; 4];
    for (i, x) in b.iter().skip(from).take(4).enumerate() {
        o[i] = *x;
    }
    DecodeError::Unsupported(o)
}

struct ModRm {
    md: u8,
    reg: u8,
    rm: u8,
}

impl D<'_> {
    fn u8(&mut self) -> R<u8> {
        let v = *self.b.get(self.p).ok_or(DecodeError::Truncated)?;
        self.p += 1;
        Ok(v)
    }
    fn i8(&mut self) -> R<i64> {
        Ok(self.u8()? as i8 as i64)
    }
    fn i16(&mut self) -> R<i64> {
        let lo = self.u8()? as u16;
        let hi = self.u8()? as u16;
        Ok((lo | hi << 8) as i16 as i64)
    }
    fn i32(&mut self) -> R<i64> {
        let mut v = 0u32;
        for i in 0..4 {
            v |= (self.u8()? as u32) << (i * 8);
        }
        Ok(v as i32 as i64)
    }
    fn i64(&mut self) -> R<i64> {
        let mut v = 0u64;
        for i in 0..8 {
            v |= (self.u8()? as u64) << (i * 8);
        }
        Ok(v as i64)
    }
    fn rex_w(&self) -> bool {
        self.rex & 8 != 0
    }
    fn rex_r(&self) -> u8 {
        (self.rex >> 2 & 1) << 3
    }
    fn rex_x(&self) -> u8 {
        (self.rex >> 1 & 1) << 3
    }
    fn rex_b(&self) -> u8 {
        (self.rex & 1) << 3
    }
    /// Operand size for "v" operands.
    fn osz(&self) -> u8 {
        if self.rex_w() {
            8
        } else if self.op16 {
            2
        } else {
            4
        }
    }
    /// Operand size for default-64 operands (push/pop/call/jmp indirect); 32 in 32-bit mode.
    fn osz64(&self) -> u8 {
        // REX.W wins over 0x66 (`66 48 50` is push rax, 8 bytes; decoder difffuzz)
        if self.rex_w() {
            8
        } else if self.op16 {
            2
        } else if self.m32 {
            4
        } else {
            8
        }
    }
    /// Size of a near branch's return address / target (call, ret, indirect jmp).
    fn near(&self) -> u8 {
        if self.m32 { 4 } else { 8 }
    }
    /// Immediate of "z" size for operand size `s` (16 or 32 bits, sign-extended).
    fn imm_z(&mut self, s: u8) -> R<i64> {
        if s == 2 { self.i16() } else { self.i32() }
    }
    fn modrm(&mut self) -> R<ModRm> {
        let m = self.u8()?;
        Ok(ModRm {
            md: m >> 6,
            reg: (m >> 3 & 7) | self.rex_r(),
            rm: m & 7,
        })
    }
    fn gpr(&self, num: u8, size: u8) -> Operand {
        if size == 1 && self.rex == 0 && (4..8).contains(&num) {
            Operand::High8(num - 4)
        } else {
            Operand::Gpr { num, size }
        }
    }
    /// The r/m operand: memory (with access size `msize`) or a register built by `reg`.
    fn rm(&mut self, m: &ModRm, msize: u8, reg: impl Fn(&Self, u8) -> Operand) -> R<Operand> {
        if m.md == 3 {
            return Ok(reg(self, m.rm | self.rex_b()));
        }
        if self.addr16 {
            // 16-bit addressing: [disp16] only (mod 00, r/m 110), zero-extended
            if m.md != 0 || m.rm != 6 {
                return Err(unsup(self.b, 0));
            }
            self.addr16_used = true;
            let disp = self.i16()? as u16 as i64;
            return Ok(Operand::Mem(Mem {
                base: NO_REG,
                index: NO_REG,
                scale: 0,
                disp,
                seg: self.seg,
                size: msize,
                addr32: true,
            }));
        }
        let mut mem = Mem {
            base: NO_REG,
            index: NO_REG,
            scale: 0,
            disp: 0,
            seg: self.seg,
            size: msize,
            addr32: self.addr32,
        };
        let mut rm = m.rm;
        if rm == 4 {
            let sib = self.u8()?;
            let idx = (sib >> 3 & 7) | self.rex_x();
            if idx != 4 {
                mem.index = idx;
                mem.scale = sib >> 6;
            }
            rm = sib & 7;
            if rm == 5 && m.md == 0 {
                mem.disp = self.i32()?;
            } else {
                mem.base = rm | self.rex_b();
            }
        } else if rm == 5 && m.md == 0 {
            // 64-bit mode: RIP-relative; 32-bit mode: absolute disp32
            if !self.m32 {
                mem.base = RIP_BASE;
            }
            mem.disp = self.i32()?;
        } else {
            mem.base = rm | self.rex_b();
        }
        match m.md {
            1 => mem.disp = self.i8()?,
            2 => mem.disp = self.i32()?,
            _ => {}
        }
        Ok(Operand::Mem(mem))
    }
    fn rm_gpr(&mut self, m: &ModRm, size: u8) -> R<Operand> {
        self.rm(m, size, |d, n| d.gpr(n, size))
    }
    fn rm_xmm(&mut self, m: &ModRm, msize: u8) -> R<Operand> {
        self.rm(m, msize, |_, n| Operand::Xmm(n))
    }
    /// mm/m operand (REX.B is ignored for an MMX register).
    fn rm_mm(&mut self, m: &ModRm, msize: u8) -> R<Operand> {
        self.rm(m, msize, |_, n| Operand::Mmx(n & 7))
    }
    fn rm_mem_only(&mut self, m: &ModRm, msize: u8) -> R<Operand> {
        if m.md == 3 {
            return Err(unsup(self.b, self.start));
        }
        self.rm(m, msize, |_, _| Operand::None)
    }
}

fn inst(op: Op, size: u8, ops: [Operand; 3]) -> Inst {
    Inst {
        op,
        len: 0,
        size,
        ops,
        cc: 0,
        rep: Rep::None,
        lock: false,
        target: 0,
        vex: 0,
        vreg: 0,
        riprel: false,
        addr_ovr: false,
        seg: Seg::None,
    }
}

const N: Operand = Operand::None;

fn alu_op(i: u8) -> Op {
    [
        Op::Add,
        Op::Or,
        Op::Adc,
        Op::Sbb,
        Op::And,
        Op::Sub,
        Op::Xor,
        Op::Cmp,
    ][i as usize & 7]
}

fn shift_op(i: u8) -> Option<Op> {
    Some(match i & 7 {
        0 => Op::Rol,
        1 => Op::Ror,
        2 => Op::Rcl,
        3 => Op::Rcr,
        4 | 6 => Op::Shl,
        5 => Op::Shr,
        _ => Op::Sar,
    })
}

/// The instructions LOCK may prefix (with a memory destination, `ops[0]`).
fn lockable(op: Op) -> bool {
    matches!(
        op,
        Op::Add
            | Op::Or
            | Op::Adc
            | Op::Sbb
            | Op::And
            | Op::Sub
            | Op::Xor
            | Op::Inc
            | Op::Dec
            | Op::Neg
            | Op::Not
            | Op::Bts
            | Op::Btr
            | Op::Btc
            | Op::Xchg
            | Op::Xadd
            | Op::Cmpxchg
            | Op::Cmpxchg8b16
    )
}

/// Decode one 64-bit-mode instruction at guest address `addr` from `bytes` (at most
/// [`MAX_LEN`] are read).
pub fn decode(bytes: &[u8], addr: u64) -> Result<Inst, DecodeError> {
    decode_mode(bytes, addr, false)
}

/// Decode one 32-bit protected-mode instruction (i386 guest).
pub fn decode32(bytes: &[u8], addr: u64) -> Result<Inst, DecodeError> {
    decode_mode(bytes, addr, true)
}

/// Whether a #GP the instruction in `bytes` raised is STATUS_PRIVILEGED_INSTRUCTION on Windows:
/// one user mode may not execute (HLT, CLI, STI, IN, OUT, INS, OUTS, CLTS, INVD, WBINVD, WRMSR,
/// RDMSR, SWAPGS: decoded as [`Op::Hlt`]). Any other #GP (a misaligned MOVAPS, MOVDQA or
/// CMPXCHG16B, LDMXCSR with reserved bits) is an access violation reading
/// 0xffff_ffff_ffff_ffff, as Windows and Wine's x86-64 #GP handler report it.
pub fn gp_is_privileged(bytes: &[u8], m32: bool) -> bool {
    decode_mode(bytes, 0, m32).is_ok_and(|i| i.op == Op::Hlt)
}

/// [`decode`] or [`decode32`].
pub fn decode_mode(bytes: &[u8], addr: u64, m32: bool) -> Result<Inst, DecodeError> {
    let mut d = D {
        b: &bytes[..bytes.len().min(MAX_LEN)],
        p: 0,
        m32,
        op16: false,
        addr32: m32,
        addr16: false,
        addr16_used: false,
        rep: 0,
        lock: false,
        seg: Seg::None,
        rex: 0,
        mand: 0,
        start: 0,
    };
    // legacy prefixes
    loop {
        let b = *d.b.get(d.p).ok_or(DecodeError::Truncated)?;
        match b {
            0x66 => {
                d.op16 = true;
                if d.mand == 0 {
                    d.mand = 0x66;
                }
            }
            // 32-bit mode: 0x67 selects 16-bit addressing (its absolute forms only)
            0x67 if d.m32 => d.addr16 = true,
            0x67 => d.addr32 = true,
            0xf2 | 0xf3 => {
                d.rep = b;
                d.mand = b;
            }
            0xf0 => d.lock = true,
            0x64 => d.seg = Seg::Fs,
            0x65 => d.seg = Seg::Gs,
            // 32-bit mode: the last segment override wins, so a CS/SS/DS/ES after FS/GS cancels
            // it (`64 3e 8b 00` reads ds:[eax]). 64-bit mode ignores these four entirely.
            0x2e | 0x36 | 0x3e | 0x26 if d.m32 => d.seg = Seg::None,
            0x2e | 0x36 | 0x3e | 0x26 => {}
            // REX (64-bit mode). Only a REX right before the opcode counts: of several, the
            // last one; a legacy prefix after one cancels it (as on hardware). Real code
            // has two in a row: a REX.W that an indirect jump ignores, then the REX that
            // extends its register.
            0x40..=0x4f if !d.m32 => {
                d.rex = b;
                d.p += 1;
                continue;
            }
            _ => break,
        }
        d.rex = 0;
        d.p += 1;
    }
    d.start = d.p;
    let mut i = decode_op(&mut d)?;
    if d.addr16 && !d.addr16_used {
        // (16-bit register-based addressing and XLAT's [BX + AL]: not supported; nor the
        // prefix where it changes nothing, which a CPU ignores)
        return Err(unsup(d.b, 0));
    }
    // LOCK is valid only on the read-modify-write instructions with a memory destination; on
    // anything else (or a register destination) the CPU raises #UD (SDM vol. 2, LOCK). Report
    // it unsupported, which the interpreter raises as #UD, instead of running it unlocked.
    if d.lock && !(lockable(i.op) && matches!(i.ops[0], Operand::Mem(_))) {
        return Err(unsup(d.b, 0));
    }
    i.len = d.p as u8;
    i.lock = d.lock;
    if i.rep == Rep::None {
        i.rep = match d.rep {
            0xf3 => Rep::Rep,
            0xf2 => Rep::Repne,
            _ => Rep::None,
        };
    }
    let next = addr.wrapping_add(d.p as u64);
    let mut riprel = false;
    for o in i.ops.iter_mut() {
        if let Operand::Mem(m) = o
            && m.base == RIP_BASE
        {
            m.base = NO_REG;
            riprel = true;
            m.disp = next.wrapping_add(m.disp as u64) as i64;
            if m.addr32 {
                m.disp = m.disp as u32 as i64;
            }
        }
    }
    i.riprel = riprel;
    if matches!(
        i.op,
        Op::Jcc | Op::Jmp | Op::Call | Op::Loop | Op::Loope | Op::Loopne | Op::Jrcxz
    ) && let Operand::Imm(rel) = i.ops[0]
    {
        i.target = next.wrapping_add(rel as u64);
        if d.m32 && d.op16 {
            // 32-bit mode with 0x66: a 16-bit operand size truncates EIP to 16 bits
            i.target &= 0xffff;
        } else if d.m32 {
            i.target = i.target as u32 as u64;
        }
        i.ops[0] = N;
    }
    Ok(i)
}

/// 32-bit-mode-only one-byte opcodes; `None` when `op` is decoded as in 64-bit mode.
fn decode_op32(d: &mut D, op: u8, s: u8) -> R<Option<Inst>> {
    let seg_push = |sel: i64| inst(Op::Push, 4, [Operand::Imm(sel), N, N]);
    Ok(Some(match op {
        0x40..=0x47 => inst(
            Op::Inc,
            s,
            [
                Operand::Gpr {
                    num: op & 7,
                    size: s,
                },
                N,
                N,
            ],
        ),
        0x48..=0x4f => inst(
            Op::Dec,
            s,
            [
                Operand::Gpr {
                    num: op & 7,
                    size: s,
                },
                N,
                N,
            ],
        ),
        0x06 | 0x16 | 0x1e => seg_push(SEL_DS),
        0x0e => seg_push(SEL_CS),
        0x07 | 0x17 | 0x1f => inst(
            Op::LoadSeg,
            2,
            [
                Operand::Mem(Mem {
                    base: 4,
                    index: NO_REG,
                    scale: 0,
                    disp: 0,
                    seg: Seg::None,
                    size: 2,
                    addr32: true,
                }),
                Operand::Imm((op >> 3) as i64),
                Operand::Imm(s as i64),
            ],
        ),
        0x27 => inst(Op::Daa, 1, [N; 3]),
        0x2f => inst(Op::Das, 1, [N; 3]),
        0x37 => inst(Op::Aaa, 1, [N; 3]),
        0x3f => inst(Op::Aas, 1, [N; 3]),
        0x60 => inst(Op::Pusha, s, [N; 3]),
        0x61 => inst(Op::Popa, s, [N; 3]),
        0x82 => {
            let m = d.modrm()?;
            let rm = d.rm_gpr(&m, 1)?;
            let imm = d.i8()?;
            inst(alu_op(m.reg), 1, [rm, Operand::Imm(imm), N])
        }
        0xd4 | 0xd5 => {
            let base = d.u8()? as i64;
            let o = if op == 0xd4 { Op::Aam } else { Op::Aad };
            inst(o, 1, [Operand::Imm(base), N, N])
        }
        // far CALL/JMP ptr16:32 (ptr16:16 with 66)
        0x9a | 0xea => {
            let off = if s == 2 {
                d.i16()? as u16 as i64
            } else {
                d.i32()? as u32 as i64
            };
            let sel = d.i16()? as u16 as i64;
            let o = if op == 0x9a { Op::FarCall } else { Op::FarJmp };
            inst(o, s, [Operand::Imm(off), Operand::Imm(sel), N])
        }
        0xce => inst(Op::Into, 0, [N; 3]),
        0xd6 => inst(Op::Salc, 1, [N; 3]),
        // BOUND r, m (with mod 3 the byte starts an EVEX prefix: not supported)
        0x62 => {
            let m = d.modrm()?;
            if m.md == 3 {
                return Err(unsup(d.b, d.start));
            }
            let r = d.gpr(m.reg, s);
            // (the operand is the pair: m16&16 or m32&32)
            let rm = d.rm(&m, 2 * s, |d, n| d.gpr(n, s))?;
            inst(Op::Bound, s, [r, rm, N])
        }
        // ARPL, LES/LDS (and their VEX reuse)
        0x63 | 0xc4 | 0xc5 => return Err(unsup(d.b, d.start)),
        _ => return Ok(None),
    }))
}

/// Memory access size of an x87 memory form (escape `op`, modrm reg field `r`); `None` for
/// encodings that do not exist. Environment images (FLDENV/FNSTENV: 28 bytes in 32-bit mode)
/// and FSAVE/FRSTOR (108) report their full size; the executor reads and writes them itself.
fn x87_mem_size(op: u8, r: u8) -> Option<u8> {
    Some(match (op, r) {
        (0xd8, _) => 4,         // arith m32fp
        (0xd9, 0 | 2 | 3) => 4, // FLD/FST/FSTP m32fp
        (0xd9, 4 | 6) => 28,    // FLDENV / FNSTENV
        (0xd9, 5 | 7) => 2,     // FLDCW / FNSTCW (decoded above)
        (0xda, _) => 4,         // arith m32int
        (0xdb, 0..=3) => 4,     // FILD/FISTTP/FIST/FISTP m32int
        (0xdb, 5 | 7) => 10,    // FLD/FSTP m80fp
        (0xdc, _) => 8,         // arith m64fp
        (0xdd, 0..=3) => 8,     // FLD/FISTTP/FST/FSTP m64
        (0xdd, 4 | 6) => 108,   // FRSTOR / FNSAVE
        (0xdd, 7) => 2,         // FNSTSW (decoded above)
        (0xde, _) => 2,         // arith m16int
        (0xdf, 0..=3) => 2,     // FILD/FISTTP/FIST/FISTP m16int
        (0xdf, 4) => 10,        // FBLD m80bcd
        (0xdf, 5 | 7) => 8,     // FILD/FISTP m64int
        (0xdf, 6) => 10,        // FBSTP m80bcd
        _ => return None,
    })
}

fn decode_op(d: &mut D) -> R<Inst> {
    let op = d.u8()?;
    // VEX (C4/C5): in 32-bit mode only when the next byte's top bits are 11 (else LES/LDS)
    if (op == 0xc4 || op == 0xc5) && (!d.m32 || d.b.get(d.p).is_some_and(|b| b >> 6 == 3)) {
        return vex::decode_vex(d, op);
    }
    let s = d.osz();
    if d.m32
        && let Some(i) = decode_op32(d, op, s)?
    {
        return Ok(i);
    }
    Ok(match op {
        0x00..=0x3f if op & 7 < 6 && !matches!(op, 0x26 | 0x2e | 0x36 | 0x3e) => {
            let a = alu_op(op >> 3);
            match op & 7 {
                0 | 1 => {
                    let sz = if op & 1 == 0 { 1 } else { s };
                    let m = d.modrm()?;
                    let r = d.gpr(m.reg, sz);
                    let rm = d.rm_gpr(&m, sz)?;
                    inst(a, sz, [rm, r, N])
                }
                2 | 3 => {
                    let sz = if op & 1 == 0 { 1 } else { s };
                    let m = d.modrm()?;
                    let r = d.gpr(m.reg, sz);
                    let rm = d.rm_gpr(&m, sz)?;
                    inst(a, sz, [r, rm, N])
                }
                4 => {
                    let imm = d.i8()?;
                    inst(
                        a,
                        1,
                        [Operand::Gpr { num: 0, size: 1 }, Operand::Imm(imm), N],
                    )
                }
                _ => {
                    let imm = d.imm_z(s)?;
                    inst(
                        a,
                        s,
                        [Operand::Gpr { num: 0, size: s }, Operand::Imm(imm), N],
                    )
                }
            }
        }
        0x50..=0x57 => {
            let sz = d.osz64();
            inst(
                Op::Push,
                sz,
                [
                    Operand::Gpr {
                        num: (op & 7) | d.rex_b(),
                        size: sz,
                    },
                    N,
                    N,
                ],
            )
        }
        0x58..=0x5f => {
            let sz = d.osz64();
            inst(
                Op::Pop,
                sz,
                [
                    Operand::Gpr {
                        num: (op & 7) | d.rex_b(),
                        size: sz,
                    },
                    N,
                    N,
                ],
            )
        }
        0x63 => {
            let m = d.modrm()?;
            let r = d.gpr(m.reg, s);
            if s == 8 {
                let rm = d.rm_gpr(&m, 4)?;
                inst(Op::Movsxd, 8, [r, rm, N])
            } else {
                let rm = d.rm_gpr(&m, s)?;
                inst(Op::Mov, s, [r, rm, N])
            }
        }
        0x68 => {
            let sz = d.osz64();
            let imm = d.imm_z(sz)?;
            inst(Op::Push, sz, [Operand::Imm(imm), N, N])
        }
        0x6a => {
            let sz = d.osz64();
            let imm = d.i8()?;
            inst(Op::Push, sz, [Operand::Imm(imm), N, N])
        }
        0x69 | 0x6b => {
            let m = d.modrm()?;
            let r = d.gpr(m.reg, s);
            let rm = d.rm_gpr(&m, s)?;
            let imm = if op == 0x69 { d.imm_z(s)? } else { d.i8()? };
            inst(Op::Imul, s, [r, rm, Operand::Imm(imm)])
        }
        0x70..=0x7f => {
            let rel = d.i8()?;
            let mut i = inst(Op::Jcc, 8, [Operand::Imm(rel), N, N]);
            i.cc = op & 0xf;
            i
        }
        0x80 | 0x81 | 0x83 => {
            let sz = if op == 0x80 { 1 } else { s };
            let m = d.modrm()?;
            let rm = d.rm_gpr(&m, sz)?;
            let imm = if op == 0x81 { d.imm_z(sz)? } else { d.i8()? };
            inst(alu_op(m.reg), sz, [rm, Operand::Imm(imm), N])
        }
        0x84..=0x8b => {
            let sz = if op & 1 == 0 { 1 } else { s };
            let m = d.modrm()?;
            let r = d.gpr(m.reg, sz);
            let rm = d.rm_gpr(&m, sz)?;
            match op {
                0x84 | 0x85 => inst(Op::Test, sz, [rm, r, N]),
                0x86 | 0x87 => inst(Op::Xchg, sz, [rm, r, N]),
                0x88 | 0x89 => inst(Op::Mov, sz, [rm, r, N]),
                _ => inst(Op::Mov, sz, [r, rm, N]),
            }
        }
        0x8c => {
            // MOV r/m16, Sreg: the flat selectors of the mode (a register destination takes
            // the operand size, zero-extended; ntdll:wow64 test_selectors reads FS in 64-bit
            // code)
            let m = d.modrm()?;
            let (cs, fs) = if d.m32 {
                (SEL_CS, SEL_FS)
            } else {
                (SEL64_CS, SEL64_FS)
            };
            let sel = match m.reg & 7 {
                1 => cs,
                4 => fs,
                0 | 2 | 3 | 5 => SEL_DS,
                _ => return Err(unsup(d.b, d.start)),
            };
            // (a register destination through rm_gpr, which applies REX.B: r8-r15)
            let sz = if m.md == 3 { s } else { 2 };
            let rm = d.rm_gpr(&m, sz)?;
            inst(Op::Mov, sz, [rm, Operand::Imm(sel), N])
        }
        0x8e => {
            // MOV Sreg, r/m16: flat segments (the selector checked, [`Op::LoadSeg`]); loading
            // CS is #UD
            let m = d.modrm()?;
            if m.reg & 7 == 1 || m.reg & 7 > 5 {
                return Err(unsup(d.b, d.start));
            }
            let src = d.rm_gpr(&m, 2)?;
            inst(
                Op::LoadSeg,
                2,
                [src, Operand::Imm((m.reg & 7) as i64), Operand::Imm(0)],
            )
        }
        0x8d => {
            let m = d.modrm()?;
            let r = d.gpr(m.reg, s);
            let rm = d.rm_mem_only(&m, 0)?;
            inst(Op::Lea, s, [r, rm, N])
        }
        0x8f => {
            let m = d.modrm()?;
            if m.reg & 7 != 0 {
                return Err(unsup(d.b, d.start));
            }
            let sz = d.osz64();
            let rm = d.rm_gpr(&m, sz)?;
            inst(Op::Pop, sz, [rm, N, N])
        }
        0x90 if d.rex_b() == 0 => {
            if d.rep == 0xf3 {
                d.rep = 0;
                inst(Op::Pause, 0, [N; 3])
            } else {
                inst(Op::Nop, 0, [N; 3])
            }
        }
        0x90..=0x97 => inst(
            Op::Xchg,
            s,
            [
                Operand::Gpr {
                    num: (op & 7) | d.rex_b(),
                    size: s,
                },
                Operand::Gpr { num: 0, size: s },
                N,
            ],
        ),
        0x98 => inst(Op::Cbw, s, [N; 3]),
        0x99 => inst(Op::Cwd, s, [N; 3]),
        0x9b => inst(Op::Fwait, 0, [N; 3]),
        0xd8..=0xdf => {
            let m = d.modrm()?;
            match (op, m.md == 3, m.reg & 7, m.rm & 7) {
                (0xd9, false, 5, _) => {
                    let rm = d.rm_mem_only(&m, 2)?;
                    inst(Op::Fldcw, 2, [rm, N, N])
                }
                (0xd9, false, 7, _) => {
                    let rm = d.rm_mem_only(&m, 2)?;
                    inst(Op::Fnstcw, 2, [rm, N, N])
                }
                (0xdd, false, 7, _) => {
                    let rm = d.rm_mem_only(&m, 2)?;
                    inst(Op::Fnstsw, 2, [rm, N, N])
                }
                (0xdb, true, 4, 3) => inst(Op::Fninit, 0, [N; 3]),
                (0xdb, true, 4, 2) => inst(Op::Fnclex, 0, [N; 3]),
                (0xdf, true, 4, 0) => inst(Op::Fnstsw, 2, [Operand::Gpr { num: 0, size: 2 }, N, N]),
                (_, true, _, _) => {
                    let modrm = 0xc0 | (m.reg & 7) << 3 | (m.rm & 7);
                    inst(Op::X87(((op as u16 & 7) << 8) | modrm as u16), 0, [N; 3])
                }
                // FLDENV/FNSTENV/FRSTOR/FNSAVE with 0x66 use the 16-bit image (14/94 bytes, its
                // own layout; x87.rs tells the formats apart by this size); REX.W wins over it
                (0xd9 | 0xdd, false, 4 | 6, _) if d.osz() == 2 => {
                    let msize = if op == 0xd9 { 14 } else { 94 };
                    let rm = d.rm_mem_only(&m, msize)?;
                    inst(
                        Op::X87(((op as u16 & 7) << 8) | ((m.reg & 7) << 3) as u16),
                        msize,
                        [rm, N, N],
                    )
                }
                _ => {
                    let msize = x87_mem_size(op, m.reg & 7).ok_or_else(|| unsup(d.b, d.start))?;
                    let rm = d.rm_mem_only(&m, msize)?;
                    inst(
                        Op::X87(((op as u16 & 7) << 8) | ((m.reg & 7) << 3) as u16),
                        msize,
                        [rm, N, N],
                    )
                }
            }
        }
        0x9c => inst(Op::Pushf, d.osz64(), [N; 3]),
        0x9d => inst(Op::Popf, d.osz64(), [N; 3]),
        0x9e => inst(Op::Sahf, 1, [N; 3]),
        0x9f => inst(Op::Lahf, 1, [N; 3]),
        0xd7 => {
            let m = Operand::Mem(Mem {
                base: 3,
                index: NO_REG,
                scale: 0,
                disp: 0,
                seg: d.seg,
                size: 1,
                addr32: d.addr32,
            });
            inst(Op::Xlat, 1, [m, N, N])
        }
        0xc8 => {
            let size = d.i16()? as u16 as i64;
            let level = d.u8()? as i64;
            inst(
                Op::Enter,
                d.osz64(),
                [Operand::Imm(size), Operand::Imm(level), N],
            )
        }
        0xa0..=0xa3 => {
            // MOV AL/eAX <-> moffs: the absolute offset has the address size
            let off = if d.addr16 {
                d.addr16_used = true;
                d.i16()? as u16 as i64
            } else if d.addr32 {
                d.i32()? as u32 as i64
            } else {
                d.i64()?
            };
            let sz = if op & 1 == 0 { 1 } else { s };
            let m = Operand::Mem(Mem {
                base: NO_REG,
                index: NO_REG,
                scale: 0,
                disp: off,
                seg: d.seg,
                size: sz,
                addr32: d.addr32,
            });
            let a = Operand::Gpr { num: 0, size: sz };
            if op < 0xa2 {
                inst(Op::Mov, sz, [a, m, N])
            } else {
                inst(Op::Mov, sz, [m, a, N])
            }
        }
        0xa4..=0xa7 | 0xaa..=0xaf => {
            let sz = if op & 1 == 0 { 1 } else { s };
            let o = match op & 0xfe {
                0xa4 => Op::Movs,
                0xa6 => Op::Cmps,
                0xaa => Op::Stos,
                0xac => Op::Lods,
                _ => Op::Scas,
            };
            let mut i = inst(o, sz, [N; 3]);
            if d.addr16 {
                d.addr16_used = true;
                i.addr_ovr = true;
            } else if d.addr32 && !d.m32 {
                // 64-bit code with 0x67: ESI, EDI and ECX (audit D3)
                i.addr_ovr = true;
            }
            if matches!(o, Op::Movs | Op::Cmps | Op::Lods) {
                // the DS:rSI source takes an FS or GS override (audit SEG; `d.seg` is None
                // for the others: no-ops in 64-bit code, flat in 32-bit code)
                i.seg = d.seg;
            }
            i
        }
        0xa8 => {
            let imm = d.i8()?;
            inst(
                Op::Test,
                1,
                [Operand::Gpr { num: 0, size: 1 }, Operand::Imm(imm), N],
            )
        }
        0xa9 => {
            let imm = d.imm_z(s)?;
            inst(
                Op::Test,
                s,
                [Operand::Gpr { num: 0, size: s }, Operand::Imm(imm), N],
            )
        }
        0xb0..=0xb7 => {
            let imm = d.u8()? as i64;
            inst(
                Op::Mov,
                1,
                [d.gpr((op & 7) | d.rex_b(), 1), Operand::Imm(imm), N],
            )
        }
        0xb8..=0xbf => {
            let imm = match s {
                8 => d.i64()?,
                2 => d.i16()? as u16 as i64,
                _ => d.i32()? as u32 as i64,
            };
            inst(
                Op::Mov,
                s,
                [
                    Operand::Gpr {
                        num: (op & 7) | d.rex_b(),
                        size: s,
                    },
                    Operand::Imm(imm),
                    N,
                ],
            )
        }
        0xc0 | 0xc1 | 0xd0..=0xd3 => {
            let sz = if op & 1 == 0 { 1 } else { s };
            let m = d.modrm()?;
            let rm = d.rm_gpr(&m, sz)?;
            let cnt = match op {
                0xc0 | 0xc1 => Operand::Imm(d.u8()? as i64),
                0xd0 | 0xd1 => Operand::Imm(1),
                _ => Operand::Gpr { num: 1, size: 1 },
            };
            let o = shift_op(m.reg).ok_or_else(|| unsup(d.b, d.start))?;
            inst(o, sz, [rm, cnt, N])
        }
        0xc2 => {
            let imm = d.i16()? as u16 as i64;
            inst(Op::Ret, d.near(), [Operand::Imm(imm), N, N])
        }
        0xc3 => inst(Op::Ret, d.near(), [Operand::Imm(0), N, N]),
        // far RET: offset and CS slots of the operand size (REX.W: 8)
        0xca => {
            let imm = d.i16()? as u16 as i64;
            inst(Op::Retf, s, [Operand::Imm(imm), N, N])
        }
        0xcb => inst(Op::Retf, s, [Operand::Imm(0), N, N]),
        0xc6 | 0xc7 => {
            let sz = if op == 0xc6 { 1 } else { s };
            let m = d.modrm()?;
            if m.reg & 7 != 0 {
                return Err(unsup(d.b, d.start));
            }
            let rm = d.rm_gpr(&m, sz)?;
            let imm = if sz == 1 { d.i8()? } else { d.imm_z(sz)? };
            inst(Op::Mov, sz, [rm, Operand::Imm(imm), N])
        }
        0xc9 => inst(Op::Leave, d.osz64(), [N; 3]),
        0xcc => inst(Op::Int3, 0, [N; 3]),
        0xcd => {
            let v = d.u8()? as i64;
            inst(Op::Int, 0, [Operand::Imm(v), N, N])
        }
        0xe0..=0xe3 => {
            let rel = d.i8()?;
            let o = [Op::Loopne, Op::Loope, Op::Loop, Op::Jrcxz][op as usize - 0xe0];
            // the count register has the address size: CX in 32-bit code with 0x67
            let cs = if d.addr16 {
                d.addr16_used = true;
                2
            } else if d.addr32 {
                4
            } else {
                8
            };
            inst(o, cs, [Operand::Imm(rel), N, N])
        }
        // 32-bit mode with 0x66: CALL rel16 (pushes a 16-bit IP): not supported
        0xe8 if d.m32 && d.op16 => return Err(unsup(d.b, d.start)),
        0xe8 => {
            let rel = d.i32()?;
            inst(Op::Call, d.near(), [Operand::Imm(rel), N, N])
        }
        0xe9 => {
            // 32-bit mode with 0x66: rel16 (64-bit mode ignores 0x66 here, as Intel CPUs do)
            let rel = if d.m32 && d.op16 { d.i16()? } else { d.i32()? };
            inst(Op::Jmp, 8, [Operand::Imm(rel), N, N])
        }
        0xeb => {
            let rel = d.i8()?;
            inst(Op::Jmp, 8, [Operand::Imm(rel), N, N])
        }
        // HLT and the other instructions user mode may not execute (CLI, STI, IN, OUT, INS,
        // OUTS): #GP, which Windows reports as STATUS_PRIVILEGED_INSTRUCTION at the
        // instruction (ntdll:exception test_prot_fault)
        0xf4 | 0xfa | 0xfb | 0x6c..=0x6f | 0xec..=0xef => inst(Op::Hlt, 0, [N; 3]),
        0xe4..=0xe7 => {
            d.u8()?;
            inst(Op::Hlt, 0, [N; 3])
        }
        0xf5 => inst(Op::Cmc, 0, [N; 3]),
        0xf1 => inst(Op::Icebp, 0, [N; 3]),
        0xf6 | 0xf7 => {
            let sz = if op == 0xf6 { 1 } else { s };
            let m = d.modrm()?;
            let rm = d.rm_gpr(&m, sz)?;
            match m.reg & 7 {
                0 | 1 => {
                    let imm = if sz == 1 { d.i8()? } else { d.imm_z(sz)? };
                    inst(Op::Test, sz, [rm, Operand::Imm(imm), N])
                }
                2 => inst(Op::Not, sz, [rm, N, N]),
                3 => inst(Op::Neg, sz, [rm, N, N]),
                4 => inst(Op::Mul, sz, [rm, N, N]),
                5 => inst(Op::Imul1, sz, [rm, N, N]),
                6 => inst(Op::Div, sz, [rm, N, N]),
                _ => inst(Op::Idiv, sz, [rm, N, N]),
            }
        }
        0xf8 => inst(Op::Clc, 0, [N; 3]),
        0xf9 => inst(Op::Stc, 0, [N; 3]),
        0xfc => inst(Op::Cld, 0, [N; 3]),
        0xfd => inst(Op::Std, 0, [N; 3]),
        0xfe => {
            let m = d.modrm()?;
            let rm = d.rm_gpr(&m, 1)?;
            match m.reg & 7 {
                0 => inst(Op::Inc, 1, [rm, N, N]),
                1 => inst(Op::Dec, 1, [rm, N, N]),
                _ => return Err(unsup(d.b, d.start)),
            }
        }
        0xff => {
            let m = d.modrm()?;
            match m.reg & 7 {
                0 | 1 => {
                    let rm = d.rm_gpr(&m, s)?;
                    inst(
                        if m.reg & 7 == 0 { Op::Inc } else { Op::Dec },
                        s,
                        [rm, N, N],
                    )
                }
                // 32-bit mode with 0x66: CALL/JMP r/m16 (a 16-bit IP): not supported
                2 | 4 if d.m32 && d.op16 => return Err(unsup(d.b, d.start)),
                2 | 4 | 6 => {
                    let sz = if m.reg & 7 == 6 { d.osz64() } else { d.near() };
                    let rm = d.rm_gpr(&m, sz)?;
                    let o = match m.reg & 7 {
                        2 => Op::CallInd,
                        4 => Op::JmpInd,
                        _ => Op::Push,
                    };
                    inst(o, sz, [rm, N, N])
                }
                // far CALL/JMP m16:16/32/64 (memory only)
                3 | 5 if m.md != 3 => {
                    let rm = d.rm_gpr(&m, s)?;
                    let o = if m.reg & 7 == 3 {
                        Op::FarCall
                    } else {
                        Op::FarJmp
                    };
                    inst(o, s, [rm, N, N])
                }
                _ => return Err(unsup(d.b, d.start)),
            }
        }
        0x0f => decode_0f(d)?,
        _ => return Err(unsup(d.b, d.start)),
    })
}

fn xmm_reg(m: &ModRm) -> Operand {
    Operand::Xmm(m.reg)
}

/// The modrm reg field as an MMX register (REX.R is ignored: there are 8).
fn mm_reg(m: &ModRm) -> Operand {
    Operand::Mmx(m.reg & 7)
}

/// ADCX / ADOX r32/64, r/m32/64 (the 66/F3 prefix is mandatory: 32 bits unless REX.W).
fn adx(d: &mut D, of: bool) -> R<Inst> {
    d.op16 = false;
    d.rep = 0;
    let sz = if d.rex_w() { 8 } else { 4 };
    let m = d.modrm()?;
    let r = d.gpr(m.reg, sz);
    let rm = d.rm_gpr(&m, sz)?;
    Ok(inst(Op::Adx(of), sz, [r, rm, N]))
}

fn decode_0f(d: &mut D) -> R<Inst> {
    let op = d.u8()?;
    let s = d.osz();
    let mand = d.mand;
    // For SSE forms the 66/F2/F3 prefix is part of the opcode, not a size/rep prefix.
    let sse = |d: &mut D| {
        if d.mand == 0x66 {
            d.op16 = false;
        }
        if d.mand == 0xf2 || d.mand == 0xf3 {
            d.rep = 0;
        }
    };
    // UNPCKL/H (14, 15), MOVAP (28, 29), (U)COMI (2E, 2F) and MOVMSK (50) exist only with no
    // prefix (PS) or 66 (PD); with F2/F3 they are undefined (#UD), not the PS form.
    if matches!(op, 0x14 | 0x15 | 0x28 | 0x29 | 0x2e | 0x2f | 0x50)
        && (mand == 0xf2 || mand == 0xf3)
    {
        return Err(unsup(d.b, d.start));
    }
    Ok(match op {
        0x05 => inst(Op::Syscall, 0, [N; 3]),
        // XGETBV (0F 01 D0)
        0x01 if mand == 0 && d.b.get(d.p) == Some(&0xd0) => {
            d.p += 1;
            inst(Op::Xgetbv, 0, [N; 3])
        }
        // SWAPGS (0F 01 F8): CPL 0 only, #GP at CPL 3; it exists in 64-bit mode only (#UD in
        // 32-bit and compatibility mode, SDM)
        0x01 if mand == 0 && !d.m32 && d.b.get(d.p) == Some(&0xf8) => {
            d.p += 1;
            inst(Op::Hlt, 0, [N; 3])
        }
        // CLTS (0F 06), INVD (0F 08), WBINVD (0F 09), WRMSR (0F 30), RDMSR (0F 32): CPL 0
        // only, #GP(0) at CPL 3 (SDM), STATUS_PRIVILEGED_INSTRUCTION on Windows
        0x06 | 0x08 | 0x09 | 0x30 | 0x32 => inst(Op::Hlt, 0, [N; 3]),
        // LAR / LSL r16/32/64, r/m16 (0F 02 / 0F 03): the selector's access rights or limit
        // from Windows' GDT, ZF = whether the selector is valid and visible at CPL 3
        0x02 | 0x03 => {
            let m = d.modrm()?;
            let r = d.gpr(m.reg, s);
            let rm = if m.md == 3 {
                d.rm_gpr(&m, s)?
            } else {
                d.rm_gpr(&m, 2)?
            };
            inst(if op == 0x02 { Op::Lar } else { Op::Lsl }, s, [r, rm, N])
        }
        // VERR / VERW r/m16 (0F 00 /4, /5): ZF = the segment is readable / writable at CPL 3
        0x00 if d.b.get(d.p).is_some_and(|b| matches!(b >> 3 & 7, 4 | 5)) => {
            let m = d.modrm()?;
            // the register form names r32 (r64 with REX.W; iced), only bits 15:0 are read
            let rm = d.rm_gpr(&m, if m.md == 3 { s.max(4) } else { 2 })?;
            inst(Op::Verr(m.reg & 7 == 5), 2, [rm, N, N])
        }
        // RDTSCP (0F 01 F9)
        0x01 if mand == 0 && d.b.get(d.p) == Some(&0xf9) => {
            d.p += 1;
            inst(Op::Rdtscp, 0, [N; 3])
        }
        // SGDT / SIDT m (0F 01 /0, /1) and SMSW r/m (0F 01 /4): Windows leaves CR4.UMIP clear,
        // so user code can read them. The register forms of /0 and
        // /1 are other instructions (VMCALL, MONITOR, CLAC, ...): #UD at CPL 3, as before.
        0x01 if (mand == 0 || mand == 0x66)
            && d.b.get(d.p).is_some_and(|&b| match b >> 3 & 7 {
                0 | 1 => b >> 6 != 3,
                4 => true,
                _ => false,
            }) =>
        {
            let m = d.modrm()?;
            if m.reg & 7 == 4 {
                let sz = if m.md == 3 { s } else { 2 };
                let rm = d.rm_gpr(&m, sz)?;
                inst(Op::Smsw, sz, [rm, N, N])
            } else {
                // (the image's size, as iced reports it)
                let rm = d.rm_mem_only(&m, if d.m32 { 6 } else { 10 })?;
                inst(Op::Sdt(m.reg & 7 == 1), 0, [rm, N, N])
            }
        }
        // SLDT / STR r/m (0F 00 /0, /1): a 16-bit store to memory, the register's operand size
        // (zero-extended) to a register
        0x00 if d.b.get(d.p).is_some_and(|&b| b >> 3 & 7 <= 1) => {
            let m = d.modrm()?;
            let sz = if m.md == 3 { s } else { 2 };
            let rm = d.rm_gpr(&m, sz)?;
            inst(Op::Ssel(m.reg & 7 == 1), sz, [rm, N, N])
        }
        // CRC32 (F2 0F 38 F0/F1); ADOX (F3 0F 38 F6)
        0x38 if mand == 0xf2 || mand == 0xf3 => {
            let op2 = d.u8()?;
            match op2 {
                0xf6 if mand == 0xf3 => return adx(d, true),
                0xf0 | 0xf1 => return sse4::f0f1(d, op2),
                _ => return Err(unsup(d.b, d.start)),
            }
        }
        0x0b => inst(Op::Ud2, 0, [N; 3]),
        // PREFETCHh (0F 18 /0-3), PREFETCH / PREFETCHW / PREFETCHWT1 (0F 0D /0, /1, /2; the
        // other /r alias PREFETCH): Op::Nop with the byte memory operand and the hint as the size ([`PF_NTA`] ..
        // [`PF_W`]); hint NOPs (0F 19-1F, 0F 18 /4-7, register forms) keep no operand
        0x0d | 0x18..=0x1f => {
            let m = d.modrm()?;
            let o = d.rm(&m, 1, |_, _| N)?;
            let hint = match (op, m.reg & 7) {
                _ if m.md == 3 => 0,
                (0x18, r @ 0..=3) => PF_NTA + r,
                (0x0d, 1 | 2) => PF_W,
                (0x0d, _) => PF_T0,
                _ => 0,
            };
            if hint == 0 {
                inst(Op::Nop, 0, [N; 3])
            } else {
                inst(Op::Nop, hint, [o, N, N])
            }
        }
        0x10 | 0x11 => {
            sse(d);
            let m = d.modrm()?;
            let (o, msz) = match mand {
                0xf3 => (Op::Movss, 4),
                0xf2 => (Op::Movsd, 8),
                _ => (Op::MovX { aligned: false }, 16),
            };
            let rm = d.rm_xmm(&m, msz)?;
            let ops = if op == 0x10 {
                [xmm_reg(&m), rm, N]
            } else {
                [rm, xmm_reg(&m), N]
            };
            inst(o, msz, ops)
        }
        0x12 | 0x16 if mand == 0xf2 || mand == 0xf3 => {
            // SSE3 MOVDDUP (F2 0F 12), MOVSLDUP (F3 0F 12), MOVSHDUP (F3 0F 16)
            sse(d);
            let m = d.modrm()?;
            let (v, msz) = match (op, mand) {
                (0x12, 0xf2) => (Vx::Movddup, 8),
                (0x12, _) => (Vx::Movsldup, 16),
                (0x16, 0xf3) => (Vx::Movshdup, 16),
                _ => return Err(unsup(d.b, d.start)),
            };
            let rm = d.rm_xmm(&m, msz)?;
            inst(Op::Vx(v), 16, [xmm_reg(&m), rm, N])
        }
        0xd0 | 0x7c | 0x7d if mand == 0x66 || mand == 0xf2 => {
            // SSE3 ADDSUBPS/PD, HADDPS/PD, HSUBPS/PD
            sse(d);
            let m = d.modrm()?;
            let rm = d.rm_xmm(&m, 16)?;
            let v = match (op, mand == 0x66) {
                (0xd0, false) => Vx::AddsubPs,
                (0xd0, true) => Vx::AddsubPd,
                (0x7c, false) => Vx::HaddPs,
                (0x7c, true) => Vx::HaddPd,
                (0x7d, false) => Vx::HsubPs,
                _ => Vx::HsubPd,
            };
            inst(Op::Vx(v), 16, [xmm_reg(&m), rm, N])
        }
        0xf0 if mand == 0xf2 => {
            // SSE3 LDDQU xmm, m128
            sse(d);
            let m = d.modrm()?;
            let rm = d.rm_mem_only(&m, 16)?;
            inst(Op::Vx(Vx::Lddqu), 16, [xmm_reg(&m), rm, N])
        }
        0x38 | 0x3a if mand == 0x66 => {
            // SSSE3 (66 0F 38 xx, 66 0F 3A 0F)
            sse(d);
            let op2 = d.u8()?;
            let v = match (op, op2) {
                (0x38, 0x00) => Vx::Pshufb,
                (0x38, 0x01) => Vx::Phaddw,
                (0x38, 0x02) => Vx::Phaddd,
                (0x38, 0x03) => Vx::Phaddsw,
                (0x38, 0x04) => Vx::Pmaddubsw,
                (0x38, 0x05) => Vx::Phsubw,
                (0x38, 0x06) => Vx::Phsubd,
                (0x38, 0x07) => Vx::Phsubsw,
                (0x38, 0x08) => Vx::Psignb,
                (0x38, 0x09) => Vx::Psignw,
                (0x38, 0x0a) => Vx::Psignd,
                (0x38, 0x0b) => Vx::Pmulhrsw,
                (0x38, 0x1c) => Vx::Pabsb,
                (0x38, 0x1d) => Vx::Pabsw,
                (0x38, 0x1e) => Vx::Pabsd,
                (0x3a, 0x0f) => Vx::Palignr,
                (0x3a, 0x44) => Vx::Pclmulqdq,
                (0x38, 0xdb) => Vx::Aesimc,
                (0x38, 0xdc) => Vx::Aesenc,
                (0x38, 0xdd) => Vx::Aesenclast,
                (0x38, 0xde) => Vx::Aesdec,
                (0x38, 0xdf) => Vx::Aesdeclast,
                (0x3a, 0xdf) => Vx::Aeskeygenassist,
                (0x38, 0xf6) => return adx(d, false),
                _ => return sse4::legacy66(d, op, op2),
            };
            let m = d.modrm()?;
            let rm = d.rm_xmm(&m, 16)?;
            let third = if matches!(v, Vx::Palignr | Vx::Pclmulqdq | Vx::Aeskeygenassist) {
                Operand::Imm(d.u8()? as i64)
            } else {
                N
            };
            inst(Op::Vx(v), 16, [xmm_reg(&m), rm, third])
        }
        0x12 | 0x13 | 0x16 | 0x17 => {
            sse(d);
            if mand == 0xf2 || mand == 0xf3 {
                return Err(unsup(d.b, d.start));
            }
            let m = d.modrm()?;
            let hi = op >= 0x16;
            if m.md == 3 {
                if op & 1 != 0 || mand == 0x66 {
                    return Err(unsup(d.b, d.start));
                }
                let rm = d.rm_xmm(&m, 16)?;
                inst(
                    if hi { Op::Movlhps } else { Op::Movhlps },
                    16,
                    [xmm_reg(&m), rm, N],
                )
            } else {
                let rm = d.rm_xmm(&m, 8)?;
                let ops = if op & 1 == 0 {
                    [xmm_reg(&m), rm, N]
                } else {
                    [rm, xmm_reg(&m), N]
                };
                inst(if hi { Op::MovHi } else { Op::MovLo }, 8, ops)
            }
        }
        0x14 | 0x15 => {
            sse(d);
            let m = d.modrm()?;
            let rm = d.rm_xmm(&m, 16)?;
            let o = match (op, mand == 0x66) {
                (0x14, false) => Op::Unpcklps,
                (0x15, false) => Op::Unpckhps,
                (0x14, true) => Op::Unpcklpd,
                _ => Op::Unpckhpd,
            };
            inst(o, 16, [xmm_reg(&m), rm, N])
        }
        0x28 | 0x29 => {
            sse(d);
            let m = d.modrm()?;
            let rm = d.rm_xmm(&m, 16)?;
            let ops = if op == 0x28 {
                [xmm_reg(&m), rm, N]
            } else {
                [rm, xmm_reg(&m), N]
            };
            inst(Op::MovX { aligned: true }, 16, ops)
        }
        0x2a if mand == 0xf3 || mand == 0xf2 => {
            sse(d);
            let m = d.modrm()?;
            let isz = if d.rex_w() { 8 } else { 4 };
            let rm = d.rm_gpr(&m, isz)?;
            match mand {
                0xf3 | 0xf2 => inst(Op::Cvtsi2f(mand == 0xf2), isz, [xmm_reg(&m), rm, N]),
                _ => return Err(unsup(d.b, d.start)),
            }
        }
        0x2c | 0x2d if mand == 0xf3 || mand == 0xf2 => {
            sse(d);
            let m = d.modrm()?;
            let isz = if d.rex_w() { 8 } else { 4 };
            let dbl = match mand {
                0xf2 => true,
                0xf3 => false,
                _ => return Err(unsup(d.b, d.start)),
            };
            let rm = d.rm_xmm(&m, if dbl { 8 } else { 4 })?;
            inst(
                Op::Cvtf2si(dbl, op == 0x2c),
                isz,
                [
                    Operand::Gpr {
                        num: m.reg,
                        size: isz,
                    },
                    rm,
                    N,
                ],
            )
        }
        0x2e | 0x2f => {
            sse(d);
            let m = d.modrm()?;
            let dbl = mand == 0x66;
            let rm = d.rm_xmm(&m, if dbl { 8 } else { 4 })?;
            inst(Op::Comi(dbl, op == 0x2f), 0, [xmm_reg(&m), rm, N])
        }
        0x31 => inst(Op::Rdtsc, 0, [N; 3]),
        // MOV to/from CRn/DRn: privileged (#GP; the modrm byte is part of the instruction)
        0x20..=0x23 => {
            d.modrm()?;
            inst(Op::Hlt, 0, [N; 3])
        }
        // PUSH FS/GS: the flat selectors; POP FS/GS: the selector is dropped (flat segments,
        // the bases stay), RSP still moves (ntdll:exception: `push %gs; pop %gs`)
        0xa0 | 0xa8 => {
            // (GS is 0x2b in both modes, as SS/DS/ES)
            let sel = if op == 0xa0 { SEL_FS } else { SEL_DS };
            inst(Op::Push, d.osz64(), [Operand::Imm(sel), N, N])
        }
        0xa1 | 0xa9 => {
            let sz = d.osz64();
            inst(
                Op::LoadSeg,
                2,
                [
                    Operand::Mem(Mem {
                        base: 4,
                        index: NO_REG,
                        scale: 0,
                        disp: 0,
                        seg: Seg::None,
                        size: 2,
                        addr32: d.m32,
                    }),
                    Operand::Imm(if op == 0xa1 { 4 } else { 5 }),
                    Operand::Imm(sz as i64),
                ],
            )
        }
        0x40..=0x4f => {
            let m = d.modrm()?;
            let r = d.gpr(m.reg, s);
            let rm = d.rm_gpr(&m, s)?;
            let mut i = inst(Op::Cmov, s, [r, rm, N]);
            i.cc = op & 0xf;
            i
        }
        0x50 => {
            sse(d);
            let m = d.modrm()?;
            if m.md != 3 {
                return Err(unsup(d.b, d.start));
            }
            let rm = d.rm_xmm(&m, 16)?;
            inst(
                Op::Movmsk(mand == 0x66),
                4,
                [
                    Operand::Gpr {
                        num: m.reg,
                        size: 4,
                    },
                    rm,
                    N,
                ],
            )
        }
        0x51..=0x53 | 0x58..=0x5f if op != 0x5a && op != 0x5b => {
            if (op == 0x52 || op == 0x53) && (mand == 0x66 || mand == 0xf2) {
                return Err(unsup(d.b, d.start));
            }
            sse(d);
            let ty = match mand {
                0x66 => FpTy::Pd,
                0xf3 => FpTy::Ss,
                0xf2 => FpTy::Sd,
                _ => FpTy::Ps,
            };
            let fo = match op {
                0x51 => FpOp::Sqrt,
                0x52 => FpOp::Rsqrt,
                0x53 => FpOp::Rcp,
                0x58 => FpOp::Add,
                0x59 => FpOp::Mul,
                0x5c => FpOp::Sub,
                0x5d => FpOp::Min,
                0x5e => FpOp::Div,
                0x5f => FpOp::Max,
                _ => return Err(unsup(d.b, d.start)),
            };
            let m = d.modrm()?;
            let msz = match ty {
                FpTy::Ss => 4,
                FpTy::Sd => 8,
                _ => 16,
            };
            let rm = d.rm_xmm(&m, msz)?;
            inst(Op::Fp(fo, ty), 16, [xmm_reg(&m), rm, N])
        }
        0x54..=0x57 => {
            sse(d);
            if mand == 0xf2 || mand == 0xf3 {
                return Err(unsup(d.b, d.start));
            }
            let m = d.modrm()?;
            let rm = d.rm_xmm(&m, 16)?;
            let p = [Pi::And, Pi::AndN, Pi::Or, Pi::Xor][op as usize - 0x54];
            inst(Op::Pi(p), 16, [xmm_reg(&m), rm, N])
        }
        0x5a => {
            sse(d);
            let m = d.modrm()?;
            let (o, msz) = match mand {
                0xf3 => (Op::Cvtss2sd, 4),
                0xf2 => (Op::Cvtsd2ss, 8),
                0x66 => (Op::Cvtpd2ps, 16),
                _ => (Op::Cvtps2pd, 8),
            };
            let rm = d.rm_xmm(&m, msz)?;
            inst(o, 16, [xmm_reg(&m), rm, N])
        }
        0x5b => {
            sse(d);
            let m = d.modrm()?;
            let o = match mand {
                0x66 => Op::Cvtps2dq(false),
                0xf3 => Op::Cvtps2dq(true),
                0 => Op::Cvtdq2ps,
                _ => return Err(unsup(d.b, d.start)),
            };
            let rm = d.rm_xmm(&m, 16)?;
            inst(o, 16, [xmm_reg(&m), rm, N])
        }
        0x60..=0x6d
        | 0x74..=0x76
        | 0xd1..=0xd5
        | 0xd8..=0xe5
        | 0xe8..=0xef
        | 0xf1..=0xf6
        | 0xf8..=0xfe
            if op != 0xd6 && op != 0xd7 && op != 0xe6 && op != 0xe7 =>
        {
            if mand == 0 {
                return mmx_pi(d, op);
            }
            if mand != 0x66 {
                return Err(unsup(d.b, d.start));
            }
            sse(d);
            let p = pi_of(op);
            let m = d.modrm()?;
            let rm = d.rm_xmm(&m, 16)?;
            inst(Op::Pi(p), 16, [xmm_reg(&m), rm, N])
        }
        // ---- MMX (no mandatory prefix; crate::mmx) ----
        0x77 | 0x0e if mand == 0 => inst(Op::Emms, 0, [N; 3]),
        // MOVD/MOVQ mm, r/m32/64 and back
        0x6e | 0x7e if mand == 0 => {
            let m = d.modrm()?;
            let isz = if d.rex_w() { 8 } else { 4 };
            let rm = d.rm_gpr(&m, isz)?;
            let ops = if op == 0x6e {
                [mm_reg(&m), rm, N]
            } else {
                [rm, mm_reg(&m), N]
            };
            inst(Op::MovdQ, isz, ops)
        }
        // MOVQ mm, mm/m64 and back
        0x6f | 0x7f if mand == 0 => {
            let m = d.modrm()?;
            let rm = d.rm_mm(&m, 8)?;
            let ops = if op == 0x6f {
                [mm_reg(&m), rm, N]
            } else {
                [rm, mm_reg(&m), N]
            };
            inst(Op::MovqX, 8, ops)
        }
        // MOVNTQ m64, mm
        0xe7 if mand == 0 => {
            let m = d.modrm()?;
            let rm = d.rm_mem_only(&m, 8)?;
            inst(Op::MovqX, 8, [rm, mm_reg(&m), N])
        }
        // MOVQ2DQ xmm, mm (F3) / MOVDQ2Q mm, xmm (F2): register forms only
        0xd6 if mand == 0xf3 || mand == 0xf2 => {
            sse(d);
            let m = d.modrm()?;
            if m.md != 3 {
                return Err(unsup(d.b, d.start));
            }
            let ops = if mand == 0xf3 {
                [xmm_reg(&m), Operand::Mmx(m.rm), N]
            } else {
                [mm_reg(&m), Operand::Xmm(m.rm | d.rex_b()), N]
            };
            inst(Op::MovqX, 8, ops)
        }
        0x70 if mand == 0 => {
            let m = d.modrm()?;
            let rm = d.rm_mm(&m, 8)?;
            let imm = d.u8()? as i64;
            inst(Op::Pshufw, 8, [mm_reg(&m), rm, Operand::Imm(imm)])
        }
        // PSRLW/D/Q, PSRAW/D, PSLLW/D/Q mm, imm8
        0x71..=0x73 if mand == 0 => {
            let m = d.modrm()?;
            if m.md != 3 {
                return Err(unsup(d.b, d.start));
            }
            let lane = 2u8 << (op - 0x71);
            let kind = match (op, m.reg & 7) {
                (_, 2) => 0,
                (0x71 | 0x72, 4) => 1,
                (_, 6) => 2,
                _ => return Err(unsup(d.b, d.start)),
            };
            let imm = d.u8()? as i64;
            inst(
                Op::PshiftImm(kind, lane),
                8,
                [Operand::Mmx(m.rm), Operand::Imm(imm), N],
            )
        }
        0xc4 if mand == 0 => {
            let m = d.modrm()?;
            let src = if m.md == 3 {
                Operand::Gpr {
                    num: (m.rm) | d.rex_b(),
                    size: 4,
                }
            } else {
                d.rm_gpr(&m, 2)?
            };
            let imm = d.u8()? as i64;
            inst(Op::Pinsrw, 2, [mm_reg(&m), src, Operand::Imm(imm)])
        }
        0xc5 | 0xd7 if mand == 0 => {
            let m = d.modrm()?;
            if m.md != 3 {
                return Err(unsup(d.b, d.start));
            }
            let dst = Operand::Gpr {
                num: m.reg,
                size: 4,
            };
            if op == 0xc5 {
                let imm = d.u8()? as i64;
                inst(Op::Pextrw, 4, [dst, Operand::Mmx(m.rm), Operand::Imm(imm)])
            } else {
                inst(Op::Pmovmskb, 4, [dst, Operand::Mmx(m.rm), N])
            }
        }
        // MASKMOVQ mm1, mm2 (stores through DS:rDI)
        0xf7 if mand == 0 => {
            let m = d.modrm()?;
            if m.md != 3 {
                return Err(unsup(d.b, d.start));
            }
            let mem = Operand::Mem(Mem {
                base: 7,
                index: NO_REG,
                scale: 0,
                disp: 0,
                seg: d.seg,
                size: 8,
                addr32: d.addr32,
            });
            inst(Op::Maskmovq, 8, [mm_reg(&m), Operand::Mmx(m.rm), mem])
        }
        // CVTPI2PS / CVTPI2PD xmm, mm/m64
        0x2a if mand == 0 || mand == 0x66 => {
            sse(d);
            let m = d.modrm()?;
            let rm = d.rm_mm(&m, 8)?;
            let k = if mand == 0 {
                CvtPi::Pi2Ps
            } else {
                CvtPi::Pi2Pd
            };
            inst(Op::Cvtpi(k), 8, [xmm_reg(&m), rm, N])
        }
        // CVT(T)PS2PI mm, xmm/m64 / CVT(T)PD2PI mm, xmm/m128
        0x2c | 0x2d if mand == 0 || mand == 0x66 => {
            sse(d);
            let m = d.modrm()?;
            let trunc = op == 0x2c;
            let (k, msz) = if mand == 0 {
                (CvtPi::Ps2Pi(trunc), 8)
            } else {
                (CvtPi::Pd2Pi(trunc), 16)
            };
            let rm = d.rm_xmm(&m, msz)?;
            inst(Op::Cvtpi(k), 8, [mm_reg(&m), rm, N])
        }
        // SSSE3 MMX forms (0F 38 xx, 0F 3A 0F)
        0x38 | 0x3a if mand == 0 => {
            let op2 = d.u8()?;
            let v = match (op, op2) {
                (0x38, 0x00) => Vx::Pshufb,
                (0x38, 0x01) => Vx::Phaddw,
                (0x38, 0x02) => Vx::Phaddd,
                (0x38, 0x03) => Vx::Phaddsw,
                (0x38, 0x04) => Vx::Pmaddubsw,
                (0x38, 0x05) => Vx::Phsubw,
                (0x38, 0x06) => Vx::Phsubd,
                (0x38, 0x07) => Vx::Phsubsw,
                (0x38, 0x08) => Vx::Psignb,
                (0x38, 0x09) => Vx::Psignw,
                (0x38, 0x0a) => Vx::Psignd,
                (0x38, 0x0b) => Vx::Pmulhrsw,
                (0x38, 0x1c) => Vx::Pabsb,
                (0x38, 0x1d) => Vx::Pabsw,
                (0x38, 0x1e) => Vx::Pabsd,
                (0x3a, 0x0f) => Vx::Palignr,
                (0x38, 0xf0 | 0xf1) => return sse4::f0f1(d, op2),
                _ => return Err(unsup(d.b, d.start)),
            };
            let m = d.modrm()?;
            let rm = d.rm_mm(&m, 8)?;
            let third = if v == Vx::Palignr {
                Operand::Imm(d.u8()? as i64)
            } else {
                N
            };
            inst(Op::Vx(v), 8, [mm_reg(&m), rm, third])
        }
        0x6e | 0x7e if mand == 0x66 => {
            sse(d);
            let m = d.modrm()?;
            let isz = if d.rex_w() { 8 } else { 4 };
            let rm = d.rm_gpr(&m, isz)?;
            let ops = if op == 0x6e {
                [xmm_reg(&m), rm, N]
            } else {
                [rm, xmm_reg(&m), N]
            };
            inst(Op::MovdQ, isz, ops)
        }
        0x7e if mand == 0xf3 => {
            sse(d);
            let m = d.modrm()?;
            let rm = d.rm_xmm(&m, 8)?;
            inst(Op::MovqX, 8, [xmm_reg(&m), rm, N])
        }
        0xd6 if mand == 0x66 => {
            sse(d);
            let m = d.modrm()?;
            let rm = d.rm_xmm(&m, 8)?;
            inst(Op::MovqX, 8, [rm, xmm_reg(&m), N])
        }
        0x6f | 0x7f if mand == 0x66 || mand == 0xf3 => {
            sse(d);
            let m = d.modrm()?;
            let rm = d.rm_xmm(&m, 16)?;
            let ops = if op == 0x6f {
                [xmm_reg(&m), rm, N]
            } else {
                [rm, xmm_reg(&m), N]
            };
            inst(
                Op::MovX {
                    aligned: mand == 0x66,
                },
                16,
                ops,
            )
        }
        0xe7 if mand == 0x66 => {
            sse(d);
            let m = d.modrm()?;
            let rm = d.rm_mem_only(&m, 16)?;
            inst(Op::MovX { aligned: true }, 16, [rm, xmm_reg(&m), N])
        }
        0x2b if mand == 0 || mand == 0x66 => {
            sse(d);
            let m = d.modrm()?;
            let rm = d.rm_mem_only(&m, 16)?;
            inst(Op::MovX { aligned: true }, 16, [rm, xmm_reg(&m), N])
        }
        0x70 if mand != 0 => {
            sse(d);
            let m = d.modrm()?;
            let rm = d.rm_xmm(&m, 16)?;
            let imm = d.u8()? as i64;
            let o = match mand {
                0x66 => Op::Pshufd,
                0xf3 => Op::Pshufhw,
                _ => Op::Pshuflw,
            };
            inst(o, 16, [xmm_reg(&m), rm, Operand::Imm(imm)])
        }
        0x71..=0x73 if mand == 0x66 => {
            sse(d);
            let m = d.modrm()?;
            if m.md != 3 {
                return Err(unsup(d.b, d.start));
            }
            let lane = 2u8 << (op - 0x71);
            let kind = match (op, m.reg & 7) {
                (_, 2) => 0,
                (0x71 | 0x72, 4) => 1,
                (_, 6) => 2,
                (0x73, 3) => 3,
                (0x73, 7) => 4,
                _ => return Err(unsup(d.b, d.start)),
            };
            let imm = d.u8()? as i64;
            inst(
                Op::PshiftImm(kind, lane),
                16,
                [Operand::Xmm((m.rm) | d.rex_b()), Operand::Imm(imm), N],
            )
        }
        0x80..=0x8f => {
            // 32-bit mode with 0x66: rel16 (as JMP E9)
            let rel = if d.m32 && d.op16 { d.i16()? } else { d.i32()? };
            let mut i = inst(Op::Jcc, 8, [Operand::Imm(rel), N, N]);
            i.cc = op & 0xf;
            i
        }
        0x90..=0x9f => {
            let m = d.modrm()?;
            let rm = d.rm_gpr(&m, 1)?;
            let mut i = inst(Op::Setcc, 1, [rm, N, N]);
            i.cc = op & 0xf;
            i
        }
        0xa2 => inst(Op::Cpuid, 0, [N; 3]),
        0xa3 | 0xab | 0xb3 | 0xbb => {
            let m = d.modrm()?;
            let r = d.gpr(m.reg, s);
            let rm = d.rm_gpr(&m, s)?;
            let o = match op {
                0xa3 => Op::Bt,
                0xab => Op::Bts,
                0xb3 => Op::Btr,
                _ => Op::Btc,
            };
            inst(o, s, [rm, r, N])
        }
        0xba => {
            let m = d.modrm()?;
            let rm = d.rm_gpr(&m, s)?;
            let o = match m.reg & 7 {
                4 => Op::Bt,
                5 => Op::Bts,
                6 => Op::Btr,
                7 => Op::Btc,
                _ => return Err(unsup(d.b, d.start)),
            };
            let imm = d.u8()? as i64;
            inst(o, s, [rm, Operand::Imm(imm), N])
        }
        0xa4 | 0xa5 | 0xac | 0xad => {
            let m = d.modrm()?;
            let r = d.gpr(m.reg, s);
            let rm = d.rm_gpr(&m, s)?;
            let cnt = if op & 1 == 0 {
                Operand::Imm(d.u8()? as i64)
            } else {
                Operand::Gpr { num: 1, size: 1 }
            };
            inst(if op < 0xa8 { Op::Shld } else { Op::Shrd }, s, [rm, r, cnt])
        }
        0xae => {
            let m = d.modrm()?;
            if m.md == 3 {
                match m.reg & 7 {
                    // LFENCE/MFENCE/SFENCE are NP: with 66/F2/F3 these encodings are TPAUSE,
                    // UMWAIT, UMONITOR, INCSSP (not supported), not fences
                    // (size: the ModRM reg field, 5 LFENCE, 6 MFENCE, 7 SFENCE)
                    r @ 5..=7 if mand == 0 => inst(Op::Fence, r, [N; 3]),
                    _ => return Err(unsup(d.b, d.start)),
                }
            } else {
                if matches!(m.reg & 7, 4..=6) && mand == 0 {
                    // XSAVE / XRSTOR / XSAVEOPT m (REX.W, size 8: the 64-bit FIP/FDP form)
                    let rm = d.rm_mem_only(&m, 0)?;
                    let o = match m.reg & 7 {
                        4 => Op::Xsave(0),
                        5 => Op::Xrstor,
                        _ => Op::Xsave(1),
                    };
                    return Ok(inst(o, if d.rex_w() { 8 } else { 0 }, [rm, N, N]));
                }
                // FXSAVE/FXRSTOR/LDMXCSR/STMXCSR/CLFLUSH are NP (no 66/F2/F3: #UD); 66 /7 is
                // CLFLUSHOPT
                if mand != 0 && !(mand == 0x66 && m.reg & 7 == 7) {
                    return Err(unsup(d.b, d.start));
                }
                if m.reg & 7 <= 1 {
                    // FXSAVE / FXRSTOR m512 (REX.W, size 8: the 64-bit FIP/FDP form)
                    let rm = d.rm_mem_only(&m, 0)?;
                    let o = if m.reg & 7 == 0 {
                        Op::Fxsave
                    } else {
                        Op::Fxrstor
                    };
                    return Ok(inst(o, if d.rex_w() { 8 } else { 0 }, [rm, N, N]));
                }
                let rm = d.rm_mem_only(&m, 4)?;
                match m.reg & 7 {
                    2 => inst(Op::Ldmxcsr, 4, [rm, N, N]),
                    3 => inst(Op::Stmxcsr, 4, [rm, N, N]),
                    // (m8, as the SDM and iced name it)
                    7 => match rm {
                        Operand::Mem(mm) => {
                            inst(Op::Clflush, 0, [Operand::Mem(Mem { size: 1, ..mm }), N, N])
                        }
                        _ => return Err(unsup(d.b, d.start)),
                    },
                    _ => return Err(unsup(d.b, d.start)),
                }
            }
        }
        0xaf => {
            let m = d.modrm()?;
            let r = d.gpr(m.reg, s);
            let rm = d.rm_gpr(&m, s)?;
            inst(Op::Imul, s, [r, rm, N])
        }
        0xc7 if mand == 0 && d.b.get(d.p).is_some_and(|b| b >> 6 != 3 && b >> 3 & 7 == 4) => {
            // XSAVEC m (REX.W, size 8: the 64-bit FIP/FDP form)
            let m = d.modrm()?;
            let rm = d.rm_mem_only(&m, 0)?;
            inst(Op::Xsave(2), if d.rex_w() { 8 } else { 0 }, [rm, N, N])
        }
        // RDRAND / RDSEED r16/32/64 (0F C7 /6, /7 with a register; 66: 16 bits)
        0xc7 if (mand == 0 || mand == 0x66)
            && d.b
                .get(d.p)
                .is_some_and(|b| b >> 6 == 3 && matches!(b >> 3 & 7, 6 | 7)) =>
        {
            let m = d.modrm()?;
            let r = d.rm_gpr(&m, s)?;
            inst(Op::Rdrand(m.reg & 7 == 7), s, [r, N, N])
        }
        0xc7 => {
            let m = d.modrm()?;
            if m.md == 3 || m.reg & 7 != 1 {
                return Err(unsup(d.b, d.start));
            }
            let sz = if d.rex_w() { 16 } else { 8 };
            let rm = d.rm_mem_only(&m, sz)?;
            inst(Op::Cmpxchg8b16, sz, [rm, N, N])
        }
        // MOVNTI m32/m64, r32/r64 (NP 0F C3 /r, SSE2): a plain store here (the non-temporal hint
        // only changes caching; a normal store is at least as strongly ordered). Register
        // destinations and 66/F2/F3 prefixes are #UD.
        0xc3 => {
            if mand != 0 {
                return Err(unsup(d.b, d.start));
            }
            let m = d.modrm()?;
            let r = d.gpr(m.reg, s);
            let rm = d.rm_mem_only(&m, s)?;
            inst(Op::Mov, s, [rm, r, N])
        }
        0xb0 | 0xb1 | 0xc0 | 0xc1 => {
            let sz = if op & 1 == 0 { 1 } else { s };
            let m = d.modrm()?;
            let r = d.gpr(m.reg, sz);
            let rm = d.rm_gpr(&m, sz)?;
            inst(
                if op < 0xc0 { Op::Cmpxchg } else { Op::Xadd },
                sz,
                [rm, r, N],
            )
        }
        0xb6 | 0xb7 | 0xbe | 0xbf => {
            let ssz = if op & 1 == 0 { 1 } else { 2 };
            let m = d.modrm()?;
            let r = d.gpr(m.reg, s);
            let rm = d.rm_gpr(&m, ssz)?;
            inst(if op < 0xb8 { Op::Movzx } else { Op::Movsx }, s, [r, rm, N])
        }
        0xb8 if mand == 0xf3 => {
            d.rep = 0;
            let m = d.modrm()?;
            let r = d.gpr(m.reg, s);
            let rm = d.rm_gpr(&m, s)?;
            inst(Op::Popcnt, s, [r, rm, N])
        }
        0xbc | 0xbd => {
            let o = match (op, mand == 0xf3) {
                (0xbc, false) => Op::Bsf,
                (0xbd, false) => Op::Bsr,
                (0xbc, true) => Op::Tzcnt,
                _ => Op::Lzcnt,
            };
            if mand == 0xf3 {
                d.rep = 0;
            }
            let m = d.modrm()?;
            let r = d.gpr(m.reg, s);
            let rm = d.rm_gpr(&m, s)?;
            inst(o, s, [r, rm, N])
        }
        0xc2 => {
            sse(d);
            let ty = match mand {
                0x66 => FpTy::Pd,
                0xf3 => FpTy::Ss,
                0xf2 => FpTy::Sd,
                _ => FpTy::Ps,
            };
            let msz = match ty {
                FpTy::Ss => 4,
                FpTy::Sd => 8,
                _ => 16,
            };
            let m = d.modrm()?;
            let rm = d.rm_xmm(&m, msz)?;
            let imm = d.u8()? as i64;
            if imm > 7 {
                return Err(unsup(d.b, d.start));
            }
            inst(Op::Cmpf(ty), 16, [xmm_reg(&m), rm, Operand::Imm(imm)])
        }
        0xc6 if mand == 0 || mand == 0x66 => {
            sse(d);
            let m = d.modrm()?;
            let rm = d.rm_xmm(&m, 16)?;
            let imm = d.u8()? as i64;
            inst(
                if mand == 0 { Op::Shufps } else { Op::Shufpd },
                16,
                [xmm_reg(&m), rm, Operand::Imm(imm)],
            )
        }
        0xc8..=0xcf => inst(
            Op::Bswap,
            s,
            [
                Operand::Gpr {
                    num: (op & 7) | d.rex_b(),
                    size: s,
                },
                N,
                N,
            ],
        ),
        0xc4 if mand == 0x66 => {
            sse(d);
            let m = d.modrm()?;
            let src = if m.md == 3 {
                Operand::Gpr {
                    num: (m.rm) | d.rex_b(),
                    size: 4,
                }
            } else {
                d.rm_gpr(&m, 2)?
            };
            let imm = d.u8()? as i64;
            inst(Op::Pinsrw, 2, [xmm_reg(&m), src, Operand::Imm(imm)])
        }
        0xc5 if mand == 0x66 => {
            sse(d);
            let m = d.modrm()?;
            if m.md != 3 {
                return Err(unsup(d.b, d.start));
            }
            let rm = d.rm_xmm(&m, 16)?;
            let imm = d.u8()? as i64;
            inst(
                Op::Pextrw,
                4,
                [
                    Operand::Gpr {
                        num: m.reg,
                        size: 4,
                    },
                    rm,
                    Operand::Imm(imm),
                ],
            )
        }
        // MASKMOVDQU xmm1, xmm2 (stores through DS:rDI)
        0xf7 if mand == 0x66 => {
            sse(d);
            let m = d.modrm()?;
            if m.md != 3 {
                return Err(unsup(d.b, d.start));
            }
            let rm = d.rm_xmm(&m, 16)?;
            let mem = Operand::Mem(Mem {
                base: 7,
                index: NO_REG,
                scale: 0,
                disp: 0,
                seg: d.seg,
                size: 16,
                addr32: d.addr32,
            });
            inst(Op::Maskmovdqu, 16, [xmm_reg(&m), rm, mem])
        }
        0xd7 if mand == 0x66 => {
            sse(d);
            let m = d.modrm()?;
            if m.md != 3 {
                return Err(unsup(d.b, d.start));
            }
            let rm = d.rm_xmm(&m, 16)?;
            inst(
                Op::Pmovmskb,
                4,
                [
                    Operand::Gpr {
                        num: m.reg,
                        size: 4,
                    },
                    rm,
                    N,
                ],
            )
        }
        0xe6 if mand != 0 => {
            sse(d);
            let m = d.modrm()?;
            let (o, msz) = match mand {
                0xf3 => (Op::Cvtdq2pd, 8),
                0x66 => (Op::Cvtpd2dq(true), 16),
                _ => (Op::Cvtpd2dq(false), 16),
            };
            let rm = d.rm_xmm(&m, msz)?;
            inst(o, 16, [xmm_reg(&m), rm, N])
        }
        _ => return Err(unsup(d.b, d.start.saturating_sub(1))),
    })
}

/// The packed-integer operation of 0F 60..FE (the SSE2 and MMX forms share the opcodes).
fn pi_of(op: u8) -> Pi {
    match op {
        0x60..=0x62 => Pi::UnpackLo(1 << (op - 0x60)),
        0x63 => Pi::PackSs(2),
        0x64..=0x66 => Pi::CmpGt(1 << (op - 0x64)),
        0x67 => Pi::PackUs16,
        0x68..=0x6a => Pi::UnpackHi(1 << (op - 0x68)),
        0x6b => Pi::PackSs(4),
        0x6c => Pi::UnpackLo(8),
        0x6d => Pi::UnpackHi(8),
        0x74..=0x76 => Pi::CmpEq(1 << (op - 0x74)),
        0xd1..=0xd3 => Pi::ShrV(2 << (op - 0xd1)),
        0xd4 => Pi::Add(8),
        0xd5 => Pi::MulLo16,
        0xd8 => Pi::SubSat(1, false),
        0xd9 => Pi::SubSat(2, false),
        0xda => Pi::MinU8,
        0xdb => Pi::And,
        0xdc => Pi::AddSat(1, false),
        0xdd => Pi::AddSat(2, false),
        0xde => Pi::MaxU8,
        0xdf => Pi::AndN,
        0xe0 => Pi::Avg(1),
        0xe1 => Pi::SarV(2),
        0xe2 => Pi::SarV(4),
        0xe3 => Pi::Avg(2),
        0xe4 => Pi::MulHi16(false),
        0xe5 => Pi::MulHi16(true),
        0xe8 => Pi::SubSat(1, true),
        0xe9 => Pi::SubSat(2, true),
        0xea => Pi::MinS16,
        0xeb => Pi::Or,
        0xec => Pi::AddSat(1, true),
        0xed => Pi::AddSat(2, true),
        0xee => Pi::MaxS16,
        0xef => Pi::Xor,
        0xf1..=0xf3 => Pi::ShlV(2 << (op - 0xf1)),
        0xf4 => Pi::MulUdq,
        0xf5 => Pi::Maddwd,
        0xf6 => Pi::Sadbw,
        0xf8..=0xfb => Pi::Sub(1 << (op - 0xf8)),
        _ => Pi::Add(1 << (op - 0xfc)),
    }
}

/// An MMX packed-integer form (no mandatory prefix): mm, mm/m64.
fn mmx_pi(d: &mut D, op: u8) -> R<Inst> {
    if matches!(op, 0x6c | 0x6d) {
        return Err(unsup(d.b, d.start)); // PUNPCKLQDQ/PUNPCKHQDQ: xmm only
    }
    let m = d.modrm()?;
    // PUNPCKLBW/WD/DQ mm, mm/m32: the low unpacks read 4 bytes
    let msz = if matches!(op, 0x60..=0x62) { 4 } else { 8 };
    let rm = d.rm_mm(&m, msz)?;
    Ok(inst(Op::Pi(pi_of(op)), 8, [mm_reg(&m), rm, N]))
}

impl Inst {
    /// Whether this instruction ends a translation block (changes RIP non-sequentially or
    /// leaves the emulator).
    pub fn is_block_end(&self) -> bool {
        matches!(
            self.op,
            Op::Jcc
                | Op::Jmp
                | Op::JmpInd
                | Op::Call
                | Op::CallInd
                | Op::Ret
                | Op::Loop
                | Op::Loope
                | Op::Loopne
                | Op::Jrcxz
                | Op::Int3
                | Op::Int
                | Op::Ud2
                | Op::Hlt
                | Op::Icebp
                | Op::Syscall
                | Op::Retf
                | Op::FarJmp
                | Op::FarCall
        )
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn cpl0_instructions_icebp_and_selector_queries() {
        use super::*;
        // RDMSR, WRMSR, INVD, WBINVD, CLTS: #GP in both modes; SWAPGS: #GP in 64-bit mode,
        // #UD in 32-bit mode (x86-faults lane, faithful.c priv.*)
        for b in [
            &[0x0f, 0x32][..],
            &[0x0f, 0x30],
            &[0x0f, 0x08],
            &[0x0f, 0x09],
            &[0x0f, 0x06],
        ] {
            for i in [decode(b, 0).unwrap(), decode32(b, 0).unwrap()] {
                assert_eq!((i.op, i.len), (Op::Hlt, 2), "{b:02x?}");
            }
        }
        let i = decode(&[0x0f, 0x01, 0xf8], 0).unwrap();
        assert_eq!((i.op, i.len), (Op::Hlt, 3));
        assert!(decode32(&[0x0f, 0x01, 0xf8], 0).is_err());
        // XGETBV still decodes after the SWAPGS arm
        assert_eq!(decode(&[0x0f, 0x01, 0xd0], 0).unwrap().op, Op::Xgetbv);
        // ICEBP
        for i in [decode(&[0xf1], 0).unwrap(), decode32(&[0xf1], 0).unwrap()] {
            assert_eq!((i.op, i.len), (Op::Icebp, 1));
        }
        // lsl eax, ecx / lar rax, [rbx] / verr cx / verw [rax]
        let i = decode(&[0x0f, 0x03, 0xc1], 0).unwrap();
        assert_eq!((i.op, i.len, i.size), (Op::Lsl, 3, 4));
        let i = decode(&[0x48, 0x0f, 0x02, 0x03], 0).unwrap();
        assert_eq!((i.op, i.len, i.size), (Op::Lar, 4, 8));
        assert!(matches!(i.ops[1], Operand::Mem(Mem { size: 2, .. })));
        let i = decode32(&[0x0f, 0x00, 0xe1], 0).unwrap();
        assert_eq!((i.op, i.len), (Op::Verr(false), 3));
        let i = decode(&[0x0f, 0x00, 0x28], 0).unwrap();
        assert_eq!((i.op, i.len), (Op::Verr(true), 3));
        // SLDT / STR (0F 00 /0, /1): register and memory forms
        let i = decode(&[0x0f, 0x00, 0xc0], 0).unwrap();
        assert_eq!((i.op, i.len, i.size), (Op::Ssel(false), 3, 4));
        let i = decode(&[0x66, 0x0f, 0x00, 0xc8], 0).unwrap();
        assert_eq!((i.op, i.len, i.size), (Op::Ssel(true), 4, 2));
        let i = decode(&[0x48, 0x0f, 0x00, 0x0b], 0).unwrap();
        assert_eq!(
            (i.op, i.len, i.size),
            (Op::Ssel(true), 4, 2),
            "m16 whatever REX.W"
        );
        // SGDT / SIDT m, SMSW r/m (0F 01 /0, /1, /4)
        let i = decode32(&[0x0f, 0x01, 0x05, 0, 0, 0, 0], 0).unwrap();
        assert_eq!((i.op, i.len), (Op::Sdt(false), 7));
        let i = decode(&[0x66, 0x0f, 0x01, 0x4c, 0x24, 0x08], 0).unwrap();
        assert_eq!((i.op, i.len), (Op::Sdt(true), 6));
        let i = decode(&[0x49, 0x0f, 0x01, 0xe0], 0).unwrap();
        assert_eq!((i.op, i.len, i.size), (Op::Smsw, 4, 8));
        assert!(matches!(i.ops[0], Operand::Gpr { num: 8, size: 8 }));
        let i = decode(&[0x0f, 0x01, 0x20], 0).unwrap();
        assert_eq!((i.op, i.len, i.size), (Op::Smsw, 3, 2));
        // their register-form neighbours stay #UD (VMCALL, VMLAUNCH, MONITOR, MWAIT, CLAC, STAC,
        // ENCLS), as do LLDT, LTR, LGDT, LIDT, LMSW and INVLPG's encodings
        for b in [0xc1, 0xc2, 0xc8, 0xc9, 0xca, 0xcb, 0xcf] {
            assert!(decode(&[0x0f, 0x01, b], 0).is_err(), "0f 01 {b:02x}");
        }
        for b in [0x10, 0x18, 0x30, 0x38] {
            assert!(decode(&[0x0f, 0x01, b], 0).is_err(), "0f 01 {b:02x}");
        }
        for b in [0x10, 0x18] {
            assert!(decode(&[0x0f, 0x00, b], 0).is_err(), "0f 00 {b:02x}");
        }
    }

    #[test]
    fn privileged_instructions_and_fs_gs_push_pop() {
        use super::*;
        // CLI, STI, IN/OUT (with and without imm8), INS/OUTS, MOV CRn/DRn: #GP (Op::Hlt)
        for (b, len) in [
            (&[0xfa][..], 1),
            (&[0xfb], 1),
            (&[0x6c], 1),
            (&[0x6f], 1),
            (&[0xe4, 0x11], 2),
            (&[0xe7, 0x11], 2),
            (&[0xec], 1),
            (&[0xef], 1),
            (&[0x0f, 0x20, 0xc0], 3),
            (&[0x0f, 0x23, 0xf8], 3),
        ] {
            let i = decode(b, 0).unwrap();
            assert_eq!((i.op, i.len), (Op::Hlt, len), "{b:02x?}");
        }
        // 66 0f a8 / 66 0f a9: push/pop %gs (16-bit); 0f a0: push %fs (64-bit)
        let i = decode(&[0x66, 0x0f, 0xa8], 0).unwrap();
        assert_eq!((i.op, i.size), (Op::Push, 2));
        assert!(matches!(i.ops[0], Operand::Imm(SEL_DS)));
        let i = decode(&[0x66, 0x0f, 0xa9], 0).unwrap();
        assert_eq!(i.op, Op::LoadSeg);
        assert!(matches!(i.ops[1], Operand::Imm(5)) && matches!(i.ops[2], Operand::Imm(2)));
        let i = decode(&[0x0f, 0xa0], 0).unwrap();
        assert_eq!((i.op, i.size), (Op::Push, 8));
        assert!(matches!(i.ops[0], Operand::Imm(SEL64_FS)));
        let i = decode(&[0x0f, 0xa1], 0).unwrap();
        assert!(matches!(i.ops[1], Operand::Imm(4)) && matches!(i.ops[2], Operand::Imm(8)));
        let i = decode32(&[0x0f, 0xa9], 0).unwrap();
        assert!(matches!(i.ops[2], Operand::Imm(4)));
        // 32-bit POP SS (0x17): checked, 4 bytes
        let i = decode32(&[0x17], 0).unwrap();
        assert_eq!(i.op, Op::LoadSeg);
        assert!(matches!(i.ops[1], Operand::Imm(2)) && matches!(i.ops[2], Operand::Imm(4)));
    }

    #[test]
    fn only_the_rex_right_before_the_opcode_counts() {
        use super::*;
        // rex.W rex.B jmp *%r10 (Boost.Context jump_fcontext): the second REX applies
        let i = decode(&[0x48, 0x41, 0xff, 0xe2], 0).unwrap();
        assert_eq!((i.op, i.len), (Op::JmpInd, 4));
        assert!(
            matches!(i.ops[0], Operand::Gpr { num: 10, size: 8 }),
            "{:?}",
            i.ops[0]
        );
        // rex.B rex.W mov %rax,%rcx: REX.W only (no r8-r15)
        let i = decode(&[0x41, 0x48, 0x89, 0xc1], 0).unwrap();
        assert_eq!((i.op, i.size, i.len), (Op::Mov, 8, 4));
        assert!(
            matches!(i.ops[0], Operand::Gpr { num: 1, size: 8 }),
            "{:?}",
            i.ops[0]
        );
        // a legacy prefix after a REX cancels it: 48 66 89 c1 = mov %ax,%cx
        let i = decode(&[0x48, 0x66, 0x89, 0xc1], 0).unwrap();
        assert_eq!((i.op, i.size, i.len), (Op::Mov, 2, 4));
        // 32-bit mode: 0x41 is still INC %ecx
        let i = decode32(&[0x41], 0).unwrap();
        assert_eq!(i.len, 1);
    }

    #[test]
    fn segment_register_moves_in_both_modes() {
        use super::*;
        let imm = |i: &Inst| match i.ops[1] {
            Operand::Imm(v) => v,
            o => panic!("{o:?}"),
        };
        // 64-bit: mov %fs,%eax / mov %cs,%rax / mov %gs,(%rcx) / mov %ss,%ax
        let i = decode(&[0x8c, 0xe0], 0).unwrap();
        assert_eq!((i.op, i.size, imm(&i), i.len), (Op::Mov, 4, SEL64_FS, 2));
        let i = decode(&[0x48, 0x8c, 0xc8], 0).unwrap();
        assert_eq!((i.size, imm(&i)), (8, SEL64_CS));
        // REX.B: mov %fs,%r8d / mov %cs,%r8
        let i = decode(&[0x41, 0x8c, 0xe0], 0).unwrap();
        assert!(
            matches!(i.ops[0], Operand::Gpr { num: 8, size: 4 }),
            "{:?}",
            i.ops[0]
        );
        let i = decode(&[0x49, 0x8c, 0xc8], 0).unwrap();
        assert!(
            matches!(i.ops[0], Operand::Gpr { num: 8, size: 8 }),
            "{:?}",
            i.ops[0]
        );
        let i = decode(&[0x8c, 0x29], 0).unwrap();
        assert!(matches!(i.ops[0], Operand::Mem(_)));
        assert_eq!((i.size, imm(&i)), (2, SEL_DS));
        let i = decode(&[0x66, 0x8c, 0xd0], 0).unwrap();
        assert_eq!((i.size, imm(&i)), (2, SEL_DS));
        // 64-bit: mov %ax,%ds and mov (%rcx),%gs are ignored; mov to CS and sreg 6/7 are #UD
        assert_eq!(decode(&[0x8e, 0xd8], 0).unwrap().op, Op::LoadSeg);
        assert_eq!(decode(&[0x8e, 0x29], 0).unwrap().op, Op::LoadSeg);
        assert!(decode(&[0x8e, 0xc8], 0).is_err());
        assert!(decode(&[0x8c, 0xf0], 0).is_err());
        // 32-bit: the WoW64 selectors
        let i = decode32(&[0x8c, 0xc8], 0).unwrap();
        assert_eq!((i.size, imm(&i)), (4, SEL_CS));
        let i = decode32(&[0x8c, 0xe0], 0).unwrap();
        assert_eq!(imm(&i), SEL_FS);
    }

    use super::*;

    #[test]
    fn basic_lengths() {
        // mov rax, [rip+0x10]
        let i = decode(&[0x48, 0x8b, 0x05, 0x10, 0, 0, 0], 0x1000).unwrap();
        assert_eq!(i.len, 7);
        assert_eq!(i.op, Op::Mov);
        match i.ops[1] {
            Operand::Mem(m) => assert_eq!(m.disp, 0x1017),
            _ => panic!(),
        }
        // add dword [rbx+rcx*4+8], 5
        let i = decode(&[0x83, 0x44, 0x8b, 0x08, 0x05], 0).unwrap();
        assert_eq!((i.op, i.len, i.size), (Op::Add, 5, 4));
        // jne -2
        let i = decode(&[0x75, 0xfe], 0x100).unwrap();
        assert_eq!((i.op, i.cc, i.target), (Op::Jcc, 5, 0x100));
        // movabs rax, imm64
        let i = decode(&[0x48, 0xb8, 1, 2, 3, 4, 5, 6, 7, 8], 0).unwrap();
        assert_eq!(i.len, 10);
        // mov ah, 1 vs mov spl, 1
        let i = decode(&[0xb4, 1], 0).unwrap();
        assert_eq!(i.ops[0], Operand::High8(0));
        let i = decode(&[0x40, 0xb4, 1], 0).unwrap();
        assert_eq!(i.ops[0], Operand::Gpr { num: 4, size: 1 });
        // paddd xmm1, xmm2
        let i = decode(&[0x66, 0x0f, 0xfe, 0xca], 0).unwrap();
        assert_eq!(i.op, Op::Pi(Pi::Add(4)));
        assert_eq!(i.ops[..2], [Operand::Xmm(1), Operand::Xmm(2)]);
    }

    /// 32-bit code's 0x67 (16-bit addressing): the absolute forms are the 32-bit absolute ones
    /// with a 16-bit offset, with a segment override too (a program that used one
    /// stopped with "illegal instruction", rc6 QA M2).
    #[test]
    fn addr16_absolute_forms_in_32_bit_code() {
        use super::*;
        let same = |a: &[u8], b: &[u8]| {
            let x = decode_mode(a, 0x1000, true).unwrap();
            let y = decode_mode(b, 0x1000, true).unwrap();
            assert_eq!(x.len as usize, a.len(), "{a:02x?}");
            assert_eq!(
                (x.op, x.size, x.ops),
                (y.op, y.size, y.ops),
                "{a:02x?} vs {b:02x?}"
            );
        };
        // mov edx, fs:[30h]
        same(
            &[0x64, 0x67, 0x8b, 0x16, 0x30, 0x00],
            &[0x64, 0x8b, 0x15, 0x30, 0, 0, 0],
        );
        // a 16-bit offset is zero-extended
        same(
            &[0x67, 0x8b, 0x06, 0xfe, 0xff],
            &[0x8b, 0x05, 0xfe, 0xff, 0, 0],
        );
        // moffs16: mov eax, fs:[18h]; mov [1234h], al
        same(
            &[0x64, 0x67, 0xa1, 0x18, 0x00],
            &[0x64, 0xa1, 0x18, 0, 0, 0],
        );
        same(&[0x67, 0xa2, 0x34, 0x12], &[0xa2, 0x34, 0x12, 0, 0]);
        // lea and a store
        same(
            &[0x67, 0x8d, 0x06, 0x10, 0x00],
            &[0x8d, 0x05, 0x10, 0, 0, 0],
        );
        same(
            &[0x67, 0x89, 0x1e, 0x2c, 0x00],
            &[0x89, 0x1d, 0x2c, 0, 0, 0],
        );
        // the implicit registers the prefix narrows: SI/DI/CX of the string instructions,
        // CX of JCXZ and LOOP
        for (b, op, size, addr_ovr) in [
            (&[0x67, 0xa4][..], Op::Movs, 1, true),
            (&[0xf3, 0x67, 0xab], Op::Stos, 4, true),
            (&[0x67, 0x66, 0xa7], Op::Cmps, 2, true),
            (&[0xa4], Op::Movs, 1, false),
            (&[0x67, 0xe3, 0x00], Op::Jrcxz, 2, false),
            (&[0x67, 0xe2, 0xfd], Op::Loop, 2, false),
            (&[0xe1, 0xfe], Op::Loope, 4, false),
        ] {
            let i = decode_mode(b, 0x1000, true).unwrap();
            assert_eq!(
                (i.op, i.size, i.addr_ovr, i.len as usize),
                (op, size, addr_ovr, b.len()),
                "{b:02x?}"
            );
        }
        // 16-bit register-based forms, XLAT's [bx+al] and a prefix that changes nothing stay
        // unsupported
        for b in [
            &[0x67, 0x8b, 0x07][..],   // [bx]
            &[0x67, 0x8b, 0x46, 0x08], // [bp+8]
            &[0x67, 0x8b, 0x00],       // [bx+si]
            &[0x67, 0xd7],             // xlat
            &[0x67, 0x90],             // nop
        ] {
            assert!(decode_mode(b, 0, true).is_err(), "{b:02x?}");
        }
        // 64-bit code's 0x67 is unchanged (32-bit addressing)
        let i = decode_mode(&[0x67, 0x8b, 0x07], 0, false).unwrap();
        assert!(matches!(i.ops[1], Operand::Mem(m) if m.addr32 && m.base == 7));
        // ... and on its string instructions it picks ESI, EDI and ECX (audit D3)
        for (b, op, size, addr_ovr) in [
            (&[0x67, 0xa4][..], Op::Movs, 1, true),
            (&[0xf3, 0x67, 0xaa], Op::Stos, 1, true),
            (&[0x67, 0xf3, 0x48, 0xa5], Op::Movs, 8, true),
            (&[0xf2, 0x67, 0x66, 0xaf], Op::Scas, 2, true),
            (&[0x67, 0xad], Op::Lods, 4, true),
            (&[0xf3, 0xa6], Op::Cmps, 1, false),
        ] {
            let i = decode_mode(b, 0x1_4000_1000, false).unwrap();
            assert_eq!(
                (i.op, i.size, i.addr_ovr, i.len as usize),
                (op, size, addr_ovr, b.len()),
                "{b:02x?}"
            );
            assert_eq!(i.seg, Seg::None, "{b:02x?}");
        }
    }

    /// A string instruction's DS:rSI source takes an FS or GS override (audit SEG); ES:rDI
    /// takes none, the other segment prefixes are no-ops in 64-bit code, and in 32-bit code
    /// the last override wins. Without a prefix the instruction is what it was (the JIT
    /// translates only `seg == Seg::None` forms itself).
    #[test]
    fn string_instructions_keep_their_segment_override() {
        for (b, m32, op, seg) in [
            (&[0xac][..], false, Op::Lods, Seg::None),
            (&[0xf3, 0xa4], false, Op::Movs, Seg::None),
            (&[0xf3, 0xa4], true, Op::Movs, Seg::None),
            (&[0x65, 0x48, 0xad], false, Op::Lods, Seg::Gs),
            (&[0x64, 0xa4], false, Op::Movs, Seg::Fs),
            (&[0x65, 0xf3, 0xa6], false, Op::Cmps, Seg::Gs),
            (&[0x65, 0x67, 0xad], false, Op::Lods, Seg::Gs),
            (&[0x64, 0xac], true, Op::Lods, Seg::Fs),
            (&[0x64, 0x67, 0xa5], true, Op::Movs, Seg::Fs),
            (&[0x64, 0xaa], false, Op::Stos, Seg::None),
            (&[0x65, 0xae], true, Op::Scas, Seg::None),
            (&[0x2e, 0xac], false, Op::Lods, Seg::None),
            (&[0x64, 0x26, 0xac], true, Op::Lods, Seg::None),
            (&[0x26, 0x64, 0xac], true, Op::Lods, Seg::Fs),
        ] {
            let i = decode_mode(b, 0x1000, m32).unwrap();
            assert_eq!(
                (i.op, i.seg, i.len as usize),
                (op, seg, b.len()),
                "{b:02x?}"
            );
        }
    }

    /// Regressions from the differential fuzz against iced-x86 (tests/decoder_diff.rs).
    mod difffuzz {
        use super::super::*;

        fn mem(i: &Inst, k: usize) -> Mem {
            match i.ops[k] {
                Operand::Mem(m) => m,
                o => panic!("operand {k} is {o:?}"),
            }
        }

        #[test]
        fn rex_w_wins_over_66_for_push_pop() {
            // 66 4d 5e: pop r14 (REX.W: 64-bit, the 0x66 is overridden), was 2 bytes
            let i = decode(&[0x66, 0x4d, 0x5e], 0).unwrap();
            assert_eq!((i.op, i.size), (Op::Pop, 8));
            assert_eq!(i.ops[0], Operand::Gpr { num: 14, size: 8 });
            let i = decode(&[0x66, 0x48, 0x50], 0).unwrap();
            assert_eq!((i.op, i.size), (Op::Push, 8));
            // without REX.W the 0x66 still selects 16 bits
            assert_eq!(decode(&[0x66, 0x50], 0).unwrap().size, 2);
        }

        #[test]
        fn last_segment_override_wins_in_32_bit_mode() {
            // 64 3e 8b 00: mov eax, ds:[eax] (the DS override cancels FS), was fs:[eax]
            let i = decode32(&[0x64, 0x3e, 0x8b, 0x00], 0).unwrap();
            assert_eq!(mem(&i, 1).seg, Seg::None);
            let i = decode32(&[0x3e, 0x64, 0x8b, 0x00], 0).unwrap();
            assert_eq!(mem(&i, 1).seg, Seg::Fs);
            // 64-bit mode ignores CS/DS/ES/SS overrides: FS stays
            let i = decode(&[0x64, 0x2e, 0x8b, 0x00], 0).unwrap();
            assert_eq!(mem(&i, 1).seg, Seg::Fs);
        }

        #[test]
        fn lock_only_on_lockable_memory_destinations() {
            for b in [
                &[0xf0, 0x01, 0xc0][..], // lock add eax, eax (register destination)
                &[0xf0, 0x03, 0x00],     // lock add eax, [rax] (memory source)
                &[0xf0, 0x39, 0x00],     // lock cmp [rax], eax (not lockable)
                &[0xf0, 0x8b, 0x00],     // lock mov eax, [rax]
                &[0xf0, 0x90],           // lock nop
                &[0xf0, 0x75, 0x00],     // lock jne
            ] {
                assert!(
                    matches!(decode(b, 0), Err(DecodeError::Unsupported(_))),
                    "{b:02x?}"
                );
            }
            assert!(decode32(&[0xf0, 0x47], 0).is_err()); // lock inc edi
            for b in [
                &[0xf0, 0x01, 0x00][..],         // lock add [rax], eax
                &[0xf0, 0x48, 0x0f, 0xc1, 0x08], // lock xadd [rax], rcx
                &[0xf0, 0x0f, 0xb1, 0x0a],       // lock cmpxchg [rdx], ecx
                &[0xf0, 0x0f, 0xc7, 0x0e],       // lock cmpxchg8b [rsi]
                &[0xf0, 0x0f, 0xba, 0x28, 0x03], // lock bts dword [rax], 3
                &[0xf0, 0xf7, 0x18],             // lock neg dword [rax]
                &[0xf0, 0xfe, 0x00],             // lock inc byte [rax]
                &[0xf0, 0x87, 0x08],             // lock xchg [rax], ecx
            ] {
                let i = decode(b, 0).unwrap_or_else(|e| panic!("{b:02x?}: {e:?}"));
                assert!(i.lock && i.len as usize == b.len(), "{b:02x?}");
            }
        }

        #[test]
        fn rel16_branches_in_32_bit_mode() {
            // 66 0f 84 rel16: je with a 16-bit displacement (5 bytes, EIP truncated to 16
            // bits); was read as rel32 (7 bytes)
            let i = decode32(&[0x66, 0x0f, 0x84, 0x34, 0x12, 0xaa, 0xbb], 0x40_1000).unwrap();
            assert_eq!((i.op, i.len, i.target), (Op::Jcc, 5, 0x2239));
            let i = decode32(&[0x66, 0xe9, 0x00, 0x80], 0x40_1000).unwrap();
            assert_eq!((i.op, i.len, i.target), (Op::Jmp, 4, 0x9004));
            let i = decode32(&[0x66, 0xeb, 0xfe], 0x40_1000).unwrap();
            assert_eq!(i.target, 0x1001);
            // CALL rel16 / CALL/JMP r/m16 push or load a 16-bit IP: not supported
            assert!(decode32(&[0x66, 0xe8, 0x00, 0x00], 0).is_err());
            assert!(decode32(&[0x66, 0xff, 0xd0], 0).is_err());
            assert!(decode32(&[0x66, 0xff, 0xe6], 0).is_err());
            // 64-bit mode ignores 0x66 on near branches (rel32)
            let i = decode(&[0x66, 0x0f, 0x84, 0, 0, 0, 0], 0).unwrap();
            assert_eq!(i.len, 7);
        }

        #[test]
        fn sse_forms_without_f2_f3_variants() {
            for b in [
                &[0xf3, 0x0f, 0x28, 0xc1][..], // (movaps) with F3: #UD
                &[0xf2, 0x0f, 0x29, 0xc1],
                &[0xf2, 0x0f, 0x14, 0xc1], // (unpcklps)
                &[0xf3, 0x0f, 0x15, 0xc1],
                &[0xf3, 0x0f, 0x2e, 0xc1], // (ucomiss)
                &[0xf2, 0x0f, 0x2f, 0xc1],
                &[0xf2, 0x0f, 0x50, 0xc1], // (movmskps)
                &[0x66, 0x0f, 0xae, 0x00], // (fxsave) is NP
                &[0x66, 0x0f, 0xae, 0x10], // (ldmxcsr)
                &[0xf3, 0x0f, 0xae, 0x38], // (clflush)
                &[0x66, 0x0f, 0xae, 0xf5], // tpause ebp, not a fence
                &[0xf3, 0x0f, 0xae, 0xe9], // incsspd ecx
            ] {
                assert!(decode(b, 0).is_err(), "{b:02x?}");
            }
            assert_eq!(
                decode(&[0x0f, 0x28, 0xc1], 0).unwrap().op,
                Op::MovX { aligned: true }
            );
            assert_eq!(
                decode(&[0x66, 0x0f, 0x2e, 0xc1], 0).unwrap().op,
                Op::Comi(true, false)
            );
            assert_eq!(decode(&[0x0f, 0xae, 0xf0], 0).unwrap().op, Op::Fence);
            // the fence's kind in the size: 5 LFENCE, 6 MFENCE, 7 SFENCE
            for (b, k) in [(0xe8u8, 5u8), (0xf0, 6), (0xf8, 7)] {
                let i = decode(&[0x0f, 0xae, b], 0).unwrap();
                assert_eq!((i.op, i.size), (Op::Fence, k), "{b:#x}");
            }
            // PREFETCHh / PREFETCHW keep the memory operand and the hint;
            // hint NOPs keep nothing
            for (b, hint) in [
                (&[0x0f, 0x18, 0x46, 0x08][..], PF_NTA),
                (&[0x0f, 0x18, 0x4e, 0x08], PF_T0),
                (&[0x0f, 0x18, 0x56, 0x08], PF_T1),
                (&[0x0f, 0x18, 0x5e, 0x08], PF_T2),
                (&[0x0f, 0x0d, 0x4e, 0x08], PF_W),
                (&[0x0f, 0x0d, 0x46, 0x08], PF_T0),
            ] {
                let i = decode(b, 0).unwrap();
                assert_eq!((i.op, i.size), (Op::Nop, hint), "{b:02x?}");
                assert!(
                    matches!(i.ops[0], Operand::Mem(m) if m.base == 6 && m.disp == 8),
                    "{b:02x?}: {:?}",
                    i.ops[0]
                );
            }
            for b in [
                &[0x0f, 0x1f, 0x44, 0x00, 0x00][..], // nop dword [rax+rax]
                &[0x0f, 0x18, 0x66, 0x08],           // 0F 18 /4: hint NOP
                &[0x0f, 0x18, 0xc0],                 // register form
            ] {
                let i = decode(b, 0).unwrap();
                assert_eq!(
                    (i.op, i.size, i.ops[0]),
                    (Op::Nop, 0, Operand::None),
                    "{b:02x?}"
                );
            }
            assert_eq!(decode(&[0x0f, 0xae, 0x00], 0).unwrap().op, Op::Fxsave);
            // 66 0f ae /7: CLFLUSHOPT
            assert_eq!(
                decode(&[0x66, 0x0f, 0xae, 0x38], 0).unwrap().op,
                Op::Clflush
            );
            assert_eq!(decode(&[0x0f, 0xae, 0x38], 0).unwrap().op, Op::Clflush);
        }

        #[test]
        fn vex_vvvv_must_be_1111_without_a_vvvv_operand() {
            // 32-bit mode: c4 e1 ba 16 c1 is vmovshdup with vvvv = 0111b; bit 3 is not a
            // register bit there but must still be 1 (#UD), was accepted
            assert!(decode32(&[0xc4, 0xe1, 0xba, 0x16, 0xc1], 0).is_err());
            assert!(decode32(&[0xc4, 0xe1, 0xfa, 0x16, 0xc1], 0).is_ok());
            // vzeroupper with vvvv != 1111b: #UD, was accepted
            assert!(decode(&[0xc5, 0xd0, 0x77], 0).is_err());
            assert_eq!(decode(&[0xc5, 0xf8, 0x77], 0).unwrap().op, Op::Vzero(false));
        }

        #[test]
        fn x87_16_bit_environment_images() {
            // 66 d9 30: fnstenv with the 14-byte 16-bit image (was run with the 28-byte one,
            // then #UD; now the 16-bit layout: x87.rs tells the formats apart by this size)
            for (b, size) in [
                ([0x66, 0xd9, 0x30], 14),
                ([0x66, 0xd9, 0x20], 14),
                ([0x66, 0xdd, 0x30], 94),
                ([0x66, 0xdd, 0x20], 94),
            ] {
                for i in [decode(&b, 0).unwrap(), decode32(&b, 0).unwrap()] {
                    assert_eq!(mem(&i, 0).size, size, "{b:02x?}");
                    assert_eq!(i.size, size, "{b:02x?}");
                }
            }
            assert_eq!(mem(&decode32(&[0xd9, 0x30], 0).unwrap(), 0).size, 28);
            assert_eq!(mem(&decode(&[0xdd, 0x30], 0).unwrap(), 0).size, 108);
            // REX.W wins over 66 (decoder_diff against iced)
            assert_eq!(
                mem(&decode(&[0x66, 0x48, 0xd9, 0x30], 0).unwrap(), 0).size,
                28
            );
            assert_eq!(
                mem(&decode(&[0x66, 0x48, 0xdd, 0x30], 0).unwrap(), 0).size,
                108
            );
        }
    }
}

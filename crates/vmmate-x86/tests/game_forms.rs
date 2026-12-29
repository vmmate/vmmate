//! Instruction forms that games ran through the interpreter helper far more
//! often than desktop programs (docs/compat/games-steam.md: FSTP m32 under Direct3D 9's
//! 24-bit x87 precision, BSR r16, CVTPS2PD, CMPXCHG16B,
//! CVTPD2PS, CVTPD2DQ, CVTPS2DQ and RDTSC), now translated:
//! - against Rosetta 2 (the oracle, or its golden data `tests/golden/game_forms.txt`), in the
//!   interpreter and in the JIT under no ordering and RCpc, from random states with edge
//!   values, every MXCSR rounding mode and every x87 precision and rounding control;
//! - the helper count: a loop over the forms makes no interpreter helper call in the JIT;
//! - what Rosetta cannot show: CMPXCHG16B's #GP on a misaligned operand, its atomicity
//!   between threads, RDTSC's agreement with the interpreter's clock.

use std::sync::atomic::Ordering;
use vmmate_x86::jit::{Config, HELPER_PROFILE, Tso, helper_profile};
use vmmate_x86::state::fl;
use vmmate_x86::testkit::{self, Case, GoldenOracle, Rng};
use vmmate_x86::{CpuState, Emulator, Fault, Mode};

/// MXCSR (flags clear, RC from the case) is loaded from data + 0x1f0 (RSI + 0xf0) and stored
/// back at RDI + 0xf0 after the form; the x87 control word from RSI + 0xf8.
const PRE: &str = "ldmxcsr 0xf0(%rsi); fninit; fldcw 0xf8(%rsi);";
const POST: &str = "; stmxcsr 0xf0(%rdi); fnstsw 0xf4(%rdi)";

/// (name, form, defined flags at the end)
const FORMS: &[(&str, &str, u64)] = &[
    ("bsr16", "bsr %cx,%ax; setz %r8b", fl::ZF),
    ("bsr16m", "bsr 0x40(%rsi),%dx; setz %r8b", fl::ZF),
    ("bsf16", "bsf %r9w,%r10w; setz %r8b", fl::ZF),
    ("bsr32", "bsr %ecx,%eax; setz %r8b", fl::ZF),
    ("bsf64", "bsf %rcx,%r9; setz %r8b", fl::ZF),
    // a flag other than ZF live after the scan (undefined on x86; the emulator keeps the
    // earlier producer's): the materializing path, checked through ZF
    (
        "bsr16cf",
        "cmp %r11,%r12; bsr %cx,%ax; setz %r8b; setc %r9b; and $0,%r9d",
        fl::ZF,
    ),
    (
        "cvtps2pd",
        "cvtps2pd %xmm1,%xmm0; cvtps2pd 0x48(%rsi),%xmm2",
        0,
    ),
    (
        "cvtpd2ps",
        "cvtpd2ps %xmm1,%xmm0; cvtpd2ps 0x50(%rsi),%xmm2",
        0,
    ),
    (
        "cvtps2dq",
        "cvtps2dq %xmm1,%xmm0; cvtps2dq 0x60(%rsi),%xmm2",
        0,
    ),
    (
        "cvttps2dq",
        "cvttps2dq %xmm1,%xmm0; cvttps2dq 0x60(%rsi),%xmm2",
        0,
    ),
    (
        "cvtpd2dq",
        "cvtpd2dq %xmm1,%xmm0; cvtpd2dq 0x50(%rsi),%xmm2",
        0,
    ),
    (
        "cvttpd2dq",
        "cvttpd2dq %xmm1,%xmm0; cvttpd2dq 0x50(%rsi),%xmm2",
        0,
    ),
    (
        "cvtsd2si",
        "cvtsd2si %xmm1,%eax; cvtss2si %xmm1,%rcx; cvtsd2si 0x50(%rsi),%r8",
        0,
    ),
    (
        "cvt_same",
        "cvtpd2ps %xmm3,%xmm3; cvtps2pd %xmm4,%xmm4; cvtps2dq %xmm5,%xmm5",
        0,
    ),
    (
        "cmpxchg16b",
        "lock cmpxchg16b 0x20(%rsi); setz %r8b; cmpxchg16b 0x30(%rsi); setz %r9b",
        fl::ZF,
    ),
    (
        "mxcsr",
        "divps %xmm1,%xmm0; stmxcsr 0x20(%rdi); ldmxcsr 0xf4(%rsi); mulps %xmm3,%xmm2; \
         stmxcsr 0x24(%rdi); ldmxcsr 0xf0(%rsi)",
        0,
    ),
    (
        "pshift",
        "mov %r10d,%eax; and $0x47,%eax; movq %rax,%xmm1; psllw %xmm1,%xmm0; psraw %xmm1,%xmm3; \
         psrlq %xmm1,%xmm4; mov %r11d,%eax; and $0x2f,%eax; movq %rax,%xmm5; psrad %xmm5,%xmm6; \
         pslld %xmm5,%xmm7; psrlw %xmm5,%xmm8; psllq %xmm5,%xmm9; psrld 0x40(%rsi),%xmm2; \
         psraw %xmm10,%xmm11",
        0,
    ),
    (
        "x87_store",
        "flds 0x70(%rsi); fstps 0x0(%rdi); fldl 0x50(%rsi); fsts 0x4(%rdi); fstps 0x8(%rdi); \
         fnsave 0x100(%rdi)",
        0,
    ),
    (
        "x87_arith",
        "flds 0x70(%rsi); fadds 0x74(%rsi); fmuls 0x78(%rsi); fstps 0x0(%rdi); \
         fldl 0x50(%rsi); fldl 0x58(%rsi); fdivrp; fsubl 0x48(%rsi); fsqrt; fstl 0x8(%rdi); \
         fldl 0x58(%rsi); fmul %st(1),%st; fstpl 0x10(%rdi); fnsave 0x100(%rdi)",
        0,
    ),
    (
        "x87_ties",
        "fldl 0x48(%rsi); faddl 0x50(%rsi); fstpl 0x0(%rdi); fldl 0x48(%rsi); \
         fsubl 0x50(%rsi); fstpl 0x8(%rdi); fldl 0x48(%rsi); fmull 0x58(%rsi); fstl 0x10(%rdi); \
         fdivl 0x58(%rsi); fstpl 0x18(%rdi); fnsave 0x100(%rdi)",
        0,
    ),
    // emu-3 (x86-emulator.md 10.28): FUCOMIP/FCOMIP and LAHF,
    // XLAT and CVTPI2PS/CVTPS2PI, RCR r32, MUL r/m8, IMUL
    // r/m8, VROUNDSD (LAHF after producers whose AF x86 defines)
    (
        "x87_comi",
        "fldl 0x48(%rsi); fldl 0x50(%rsi); fcomi %st(1),%st; setb %r8b; sete %r9b; setp %r10b; \
         fucomip %st(1),%st; seta %r11b; fstp %st(0); fnsave 0x100(%rdi)",
        fl::ZF | fl::PF | fl::CF,
    ),
    (
        "lahf",
        "add %r10,%r11; lahf; mov %eax,0x0(%rdi); sub %r9d,%ecx; lahf; mov %eax,0x4(%rdi); \
         cmp %r8b,%r12b; lahf; mov %eax,0x8(%rdi); inc %r13w; lahf; mov %eax,0xc(%rdi)",
        0,
    ),
    (
        "xlat",
        "lea 0x200(%rsi),%rbx; mov %r10d,%eax; xlat; mov %eax,0x0(%rdi); mov %r11d,%eax; \
         xlat; mov %eax,0x4(%rdi)",
        0,
    ),
    (
        "rcr32",
        "mov %r10d,%ecx; rcr %cl,%eax; setc %r8b; rcll $1,0x40(%rsi); seto %r9b; setc %r10b; \
         rcr $1,%edx",
        fl::CF | fl::OF,
    ),
    (
        "mul8",
        "mul %cl; seto %r8b; imulb 0x40(%rsi); setc %r9b",
        fl::CF | fl::OF,
    ),
    (
        "round",
        "roundsd $9,%xmm1,%xmm0; roundss $10,0x60(%rsi),%xmm2; roundpd $11,%xmm3,%xmm4; \
         roundps $8,0x60(%rsi),%xmm5; vroundsd $9,%xmm1,%xmm6,%xmm7; vroundps $10,%xmm3,%xmm8",
        0,
    ),
    (
        "cvtpi",
        "movq %r10,%mm0; cvtpi2ps %mm0,%xmm1; cvtpi2ps 0x40(%rsi),%xmm2; cvtps2pi %xmm3,%mm1; \
         cvttps2pi 0x60(%rsi),%mm2; movq %mm1,0x0(%rdi); movq %mm2,0x8(%rdi); emms",
        0,
    ),
    // emu-4 (x86-emulator.md 10.31): BZHI, VPMADDUBSW, VPSADBW,
    // ADDSUBPD, DIV r64 with a 128-bit dividend, ROUNDSD/PS with every
    // imm8 (PE reported, MXCSR's RC)
    (
        "psadbw",
        "psadbw %xmm1,%xmm0; psadbw 0x40(%rsi),%xmm2; vpsadbw %xmm3,%xmm4,%xmm5; \
         vmovdqu 0x40(%rsi),%ymm6; vmovdqu 0x50(%rsi),%ymm7; vpsadbw %ymm6,%ymm7,%ymm8; \
         vpsadbw 0x40(%rsi),%ymm7,%ymm10; vmovdqu %ymm8,0x40(%rdi); vmovdqu %ymm10,0x60(%rdi)",
        0,
    ),
    (
        "pmaddubsw",
        "pmaddubsw %xmm1,%xmm0; pmaddubsw 0x40(%rsi),%xmm2; vpmaddubsw %xmm3,%xmm4,%xmm5; \
         vmovdqu 0x40(%rsi),%ymm6; vmovdqu 0x50(%rsi),%ymm7; vpmaddubsw %ymm6,%ymm7,%ymm8; \
         vpmaddubsw 0x40(%rsi),%ymm7,%ymm10; vmovdqu %ymm8,0x40(%rdi); vmovdqu %ymm10,0x60(%rdi); \
         pcmpeqb %xmm11,%xmm11; pmaddubsw %xmm11,%xmm11; vpmaddubsw %xmm12,%xmm11,%xmm12",
        0,
    ),
    (
        "addsub",
        "addsubpd %xmm1,%xmm0; addsubps 0x40(%rsi),%xmm2; vmovupd 0x40(%rsi),%ymm3; \
         vmovupd 0x50(%rsi),%ymm4; vaddsubpd %ymm3,%ymm4,%ymm5; vaddsubps %xmm6,%xmm7,%xmm8; \
         vaddsubps 0x40(%rsi),%ymm4,%ymm10; addsubpd %xmm11,%xmm11; vmovupd %ymm5,0x40(%rdi); \
         vmovups %ymm10,0x60(%rdi)",
        0,
    ),
    (
        "bzhi",
        "mov %r10d,%eax; and $0x47,%eax; bzhi %rax,%r11,%r12; setc %r8b; setz %r9b; \
         mov %ecx,%edx; and $0x27,%edx; bzhi %edx,0x40(%rsi),%r13d; setc %r14b; sets %bl; \
         bzhi %r10,%r15,%r15; setc %bh; setl %r10b; setg %r12b; setbe %r11b",
        fl::ZF | fl::SF | fl::CF | fl::OF,
    ),
    (
        "div128",
        "mov %r10,%rax; mov %r11,%rdx; mov %r12,%rcx; or $1,%rcx; cmp %rcx,%rdx; jb 1f; \
         shr $1,%rdx; cmp %rcx,%rdx; jb 1f; xor %edx,%edx; 1: div %rcx; mov %rax,%r8; \
         mov %rdx,%r9; mov %r13d,%ecx; or $3,%ecx; mov %r14,%rax; mov %r15d,%edx; cmp %rcx,%rdx; \
         jb 2f; xor %edx,%edx; 2: div %rcx",
        0,
    ),
    (
        "round_rc",
        "roundsd $0,%xmm1,%xmm0; roundsd $4,%xmm1,%xmm2; roundss $1,0x70(%rsi),%xmm3; \
         roundpd $2,%xmm4,%xmm5; roundps $3,0x40(%rsi),%xmm6; roundps $12,%xmm7,%xmm8; \
         vroundsd $6,%xmm1,%xmm9,%xmm10; vmovupd 0x40(%rsi),%ymm11; vroundpd $1,%ymm11,%ymm12; \
         vroundss $14,%xmm13,%xmm14,%xmm15; vmovupd %ymm12,0x40(%rdi)",
        0,
    ),
    // SHRD with CF read (SHRD r32)
    (
        "shrd_cf",
        "shrd $5,%ecx,%eax; setc %r8b; shrd %cl,%edx,%r9d; setc %r10b; setz %r14b; \
         shrd $1,%r11,%r12; setc %r13b; sets %bl",
        fl::CF | fl::ZF | fl::SF,
    ),
    // emu-5 (x86-emulator.md 10.34): a renderer's helper forms (10.33). YMM upper halves are
    // loaded first where a form must zero them, and stored where the check would miss them.
    (
        "vcvtpd2ps",
        "vmovupd 0x40(%rsi),%ymm0; vcvtpd2ps %xmm1,%xmm0; vcvtpd2psx 0x40(%rsi),%xmm2; \
         vmovupd 0x40(%rsi),%ymm3; vmovupd %ymm3,%ymm4; vcvtpd2ps %ymm3,%xmm4; \
         vcvtpd2psy 0x40(%rsi),%xmm5; vcvtpd2ps %xmm6,%xmm6; vmovups %ymm0,0x40(%rdi); \
         vmovups %ymm4,0x60(%rdi)",
        0,
    ),
    (
        "vpbroadcast",
        "vmovdqu 0x40(%rsi),%ymm0; vpbroadcastb %xmm1,%xmm0; vpbroadcastw %xmm3,%xmm2; \
         vpbroadcastb 0x41(%rsi),%xmm4; vpbroadcastw 0x43(%rsi),%xmm5; vpbroadcastb %xmm6,%ymm7; \
         vpbroadcastw 0x45(%rsi),%ymm8; vpbroadcastb %xmm9,%xmm9; vmovdqu %ymm7,0x40(%rdi); \
         vmovdqu %ymm8,0x60(%rdi); vmovdqu %ymm0,0x80(%rdi)",
        0,
    ),
    // ANDN's AF and PF are undefined
    (
        "andn",
        "andn %rcx,%rdx,%rax; setz %r8b; sets %r9b; setl %bl; andn 0x40(%rsi),%r10d,%r11d; \
         setz %r12b; setc %r13b; seto %bh; andn %r14,%r14,%r15; setle %r14b",
        fl::ZF | fl::SF | fl::CF | fl::OF,
    ),
    // MULX changes no flag: the input ones must come through
    (
        "mulx",
        "mulx %rcx,%r8,%r9; mulx 0x40(%rsi),%r10d,%r11d; mulx %r12,%r13,%r13; \
         mulx %eax,%r14d,%edx; mulx %rdx,%rbx,%r15",
        fl::ARITH,
    ),
    // dword counts from RSI + 0xa0, qword counts from RSI + 0xc0 (in range, at the lane width,
    // above it, beyond the low byte; qword counts below 2^32: Rosetta shifts by a qword count's
    // low dword, tests/deviations.rs `vpsxlvq-count`)
    (
        "pvshift",
        "vmovdqu 0xa0(%rsi),%ymm1; vmovdqu 0xc0(%rsi),%ymm2; vpsllvd %xmm1,%xmm4,%xmm3; \
         vpsrlvq %xmm2,%xmm5,%xmm6; vpsravd %xmm1,%xmm8,%xmm9; vpsrlvd 0xa0(%rsi),%xmm10,%xmm11; \
         vpsllvq %xmm2,%xmm4,%xmm7; vmovdqu 0x40(%rsi),%ymm12; vpsllvq %ymm2,%ymm12,%ymm14; \
         vpsravd 0xa0(%rsi),%ymm12,%ymm15; vpsrlvd %ymm1,%ymm12,%ymm13; \
         vpsrlvq 0xc0(%rsi),%ymm12,%ymm0; vmovdqu %ymm14,0x40(%rdi); vmovdqu %ymm15,0x60(%rdi); \
         vmovdqu %ymm13,0x80(%rdi); vmovdqu %ymm0,0xa0(%rdi)",
        0,
    ),
    (
        "movbe",
        "movbe 0x40(%rsi),%eax; movbe 0x48(%rsi),%rcx; movbe 0x44(%rsi),%dx; movbe %r9,0x0(%rdi); \
         movbe %r10d,0x8(%rdi); movbe %r11w,0x10(%rdi); movbe 0x4a(%rsi),%r12w",
        0,
    ),
    (
        "popcnt",
        "popcnt %rcx,%rax; setz %r8b; popcnt 0x40(%rsi),%r9d; popcnt %r10w,%r11w; setz %r12b; \
         seto %r13b; setp %r14b; popcnt %r15,%r15; sets %bl; popcnt 0x40(%rsi),%dx; setc %bh",
        fl::ARITH,
    ),
    (
        "ptest",
        "ptest %xmm1,%xmm0; setz %r8b; setc %r9b; ptest 0x40(%rsi),%xmm2; seta %r10b; \
         vptest %xmm3,%xmm4; setz %r11b; setc %r12b; vmovdqu 0x40(%rsi),%ymm5; \
         vptest %ymm5,%ymm6; setbe %r13b; vptest 0x40(%rsi),%ymm5; sete %r14b; setc %r15b; \
         pxor %xmm9,%xmm9; ptest %xmm9,%xmm1; setz %bl; vptest %xmm7,%xmm7",
        // (Rosetta keeps AF/PF/SF/OF where x86 clears them: tests/deviations.rs `ptest-flags`)
        fl::ZF | fl::CF,
    ),
    // emu-7 (x86-emulator.md 10.37): VTESTPS/PD (as PTEST: Rosetta keeps the other flags,
    // `ptest-flags`), LZCNT (ZF, CF), RORX (no flag changes), VPINSRW, VPERMILPD
    (
        "vtest",
        "vtestps %xmm1,%xmm0; setz %r8b; setc %r9b; vtestps 0x40(%rsi),%xmm2; seta %r10b; \
         vtestpd %xmm3,%xmm4; setz %r11b; setc %r12b; vmovdqu 0x40(%rsi),%ymm5; \
         vtestps %ymm5,%ymm6; setbe %r13b; vtestpd 0x40(%rsi),%ymm5; sete %r14b; setc %r15b; \
         vtestpd 0x50(%rsi),%xmm7; setz %bl; vtestps 0x40(%rsi),%ymm5; setc %bh; \
         vtestpd %ymm5,%ymm5; setz %cl; vtestps %xmm8,%xmm8",
        fl::ZF | fl::CF,
    ),
    (
        "lzcnt",
        "lzcnt %rcx,%rax; setz %r8b; setc %r9b; lzcnt 0x40(%rsi),%r10d; setc %r11b; \
         mov %edx,%r12d; shr $13,%r12d; lzcnt %r12d,%r12d; setz %r13b; lzcnt 0x48(%rsi),%r14; \
         adc $0,%r14; xor %ebx,%ebx; lzcnt %rbx,%rbx; setc %bh; mov %r15,%rdx; shr $40,%rdx; \
         lzcnt %edx,%edx; setc %cl; lzcnt %r15d,%r15d",
        fl::ZF | fl::CF,
    ),
    (
        "rorx",
        "rorx $13,%rcx,%rax; rorx $0,%rdx,%r8; rorx $63,0x40(%rsi),%r9; rorx $7,%r10d,%r11d; \
         rorx $33,0x44(%rsi),%r12d; rorx $31,%r13d,%r13d; rorx $64,%r14,%r15",
        fl::ARITH,
    ),
    (
        "vpinsrw",
        "vmovdqu 0x40(%rsi),%ymm0; vpinsrw $3,%ecx,%xmm1,%xmm0; vpinsrw $7,0x44(%rsi),%xmm2,%xmm3; \
         vpinsrw $0x8a,%r9d,%xmm4,%xmm4; vmovdqu 0x60(%rsi),%ymm6; vpinsrw $5,0x4a(%rsi),%xmm5,%xmm6; \
         vmovdqu %ymm0,0x40(%rdi); vmovdqu %ymm6,0x60(%rdi)",
        0,
    ),
    (
        "vpermilpd",
        "vmovdqu 0x40(%rsi),%ymm0; vmovdqu 0x40(%rsi),%ymm3; vmovdqu 0x60(%rsi),%ymm4; \
         vpermilpd $0x9,%ymm3,%ymm5; vpermilpd $0x6,0x40(%rsi),%ymm6; vpermilpd %ymm4,%ymm3,%ymm7; \
         vpermilpd 0x60(%rsi),%ymm3,%ymm8; vpermilpd %xmm1,%xmm2,%xmm9; \
         vpermilpd 0x50(%rsi),%xmm10,%xmm11; vpermilpd $1,%xmm1,%xmm0; \
         vpermilpd $2,0x48(%rsi),%xmm12; vpermilpd $3,%xmm13,%xmm13; \
         vpermilpd %xmm14,%xmm14,%xmm14; vpermilpd %ymm3,%ymm3,%ymm3; vmovdqu %ymm5,0x40(%rdi); \
         vmovdqu %ymm6,0x60(%rdi); vmovdqu %ymm7,0x80(%rdi); vmovdqu %ymm8,0xa0(%rdi); \
         vmovdqu %ymm0,0xc0(%rdi); vextractf128 $1,%ymm3,%xmm15",
        0,
    ),
    // emu-7 (x86-emulator.md 10.37): F16C (VCVTPS2PH
    // with imm8 4: MXCSR's RC, any of the four here; imm8 0 and a directed imm8 too),
    // VCVTTPS2DQ and VHADDPS/PD. Halves from the edge data's 16-bit pieces, plus SNaNs and
    // denormals of both signs; upper YMM halves stored to memory where a form zeroes them
    (
        "vcvtph2ps",
        "vcvtph2ps %xmm1,%xmm0; vcvtph2ps 0x40(%rsi),%xmm2; vcvtph2ps %xmm3,%ymm4; \
         vcvtph2ps 0x50(%rsi),%ymm5; vcvtph2ps %xmm6,%ymm6; vmovdqu 0x60(%rsi),%ymm7; \
         vcvtph2ps %xmm8,%xmm7; movabs $0xfc0183ff7c010001,%rax; mov %rax,0xe0(%rdi); \
         vcvtph2ps 0xe0(%rdi),%xmm13; vmovdqu %ymm4,0x40(%rdi); vmovdqu %ymm5,0x60(%rdi); \
         vmovdqu %ymm6,0x80(%rdi); vmovdqu %ymm7,0xa0(%rdi)",
        0,
    ),
    (
        "vcvtps2ph",
        "vcvtps2ph $4,%xmm1,%xmm0; vcvtps2ph $0,%xmm2,%xmm3; vmovdqu 0x40(%rsi),%ymm4; \
         vcvtps2ph $4,%ymm4,%xmm5; vcvtps2ph $4,%xmm6,0x40(%rdi); vmovdqu 0x60(%rsi),%ymm7; \
         vcvtps2ph $0,%ymm7,0x50(%rdi); vcvtps2ph $3,%xmm8,%xmm9; vcvtps2ph $4,%xmm10,%xmm10; \
         vmovdqu 0x40(%rsi),%ymm11; vcvtps2ph $4,%xmm12,%xmm11; vcvtps2ph $6,%ymm7,%xmm13; \
         vmovdqu %ymm11,0x60(%rdi); vmovdqu %ymm5,0x80(%rdi)",
        0,
    ),
    (
        "vcvttps2dq",
        "vcvttps2dq %xmm1,%xmm0; vcvttps2dq 0x40(%rsi),%xmm2; vmovdqu 0x40(%rsi),%ymm3; \
         vcvttps2dq %ymm3,%ymm4; vcvttps2dq 0x60(%rsi),%ymm5; vcvttps2dq %xmm6,%xmm6; \
         vcvttps2dq %ymm3,%ymm3; vmovdqu %ymm4,0x40(%rdi); vmovdqu %ymm5,0x60(%rdi); \
         vmovdqu %ymm3,0x80(%rdi)",
        0,
    ),
    (
        "vhadd",
        "vhaddps %xmm1,%xmm2,%xmm0; vhaddps 0x40(%rsi),%xmm3,%xmm4; vmovdqu 0x40(%rsi),%ymm5; \
         vmovdqu 0x60(%rsi),%ymm6; vhaddps %ymm6,%ymm5,%ymm7; vhaddpd %ymm5,%ymm6,%ymm8; \
         vhaddps 0x40(%rsi),%ymm6,%ymm9; vhaddpd %xmm10,%xmm11,%xmm11; vhaddps %xmm12,%xmm12,%xmm12; \
         vmovdqu %ymm7,0x40(%rdi); vmovdqu %ymm8,0x60(%rdi); vmovdqu %ymm9,0x80(%rdi)",
        0,
    ),
];

fn f32_edge(rng: &mut Rng) -> u32 {
    let e = [
        0x7fc0_0001u32,
        0xffc0_0000,
        0x7fa0_0001,
        0x7f80_0000,
        0xff80_0000,
        0,
        0x8000_0000,
        1,
        0x807f_ffff,
        0x4f00_0000,
        0xcf00_0000,
        0x4eff_ffff,
        0x3f80_0000,
        0x3fc0_0000,
        0xbfc0_0000,
        0x4040_0000,
        0x7f7f_ffff,
    ];
    match rng.below(3) {
        0 => *rng.pick(&e),
        // halfway and near-halfway values, both signs
        1 => {
            (rng.below(1 << 24) as f32 + 0.5 * rng.below(3) as f32).to_bits()
                ^ (rng.u64() as u32 & 0x8000_0000)
        }
        _ => {
            let x = f32::from_bits((rng.u64() as u32) & 0x7fff_ffff) % 1e10;
            x.to_bits() | (rng.u64() as u32 & 0x8000_0000)
        }
    }
}

fn f64_edge(rng: &mut Rng) -> u64 {
    let e = [
        0x7ff8_0000_0000_0001u64,
        0xfff8_0000_0000_0000,
        0x7ff0_0000_0000_0001,
        0x7ff0_0000_0000_0000,
        0xfff0_0000_0000_0000,
        0,
        0x8000_0000_0000_0000,
        1,
        0x41df_ffff_ffc0_0000, // 2147483647
        0x41df_ffff_ffe0_0000, // 2147483647.5
        0x41e0_0000_0000_0000, // 2^31
        0xc1e0_0000_0000_0000, // -2^31
        0xc1e0_0000_0010_0000, // -2147483648.5
        0x47ef_ffff_e000_0000, // f32::MAX
        0x47ef_ffff_f000_0000, // f32::MAX + half an ulp
        0x3810_0000_0000_0000, // f32::MIN_POSITIVE
        0x36a0_0000_0000_0000, // a float denormal
        0x3ff8_0000_0000_0000,
        0xc004_0000_0000_0000,
    ];
    match rng.below(3) {
        0 => *rng.pick(&e),
        1 => {
            (rng.below(1 << 31) as f64 + 0.5 * rng.below(3) as f64).to_bits()
                ^ (rng.u64() & 1 << 63)
        }
        _ => {
            // a double near a float: the rounding to single and to 24 bits matters
            let f = f32::from_bits(rng.u64() as u32 & 0x7f7f_ffff) as f64;
            (f.to_bits() ^ (rng.u64() & 0x3fff_ffff)) | (rng.u64() & 1 << 63)
        }
    }
}

fn xmm_edge(rng: &mut Rng) -> [u64; 2] {
    if rng.below(2) == 0 {
        [f64_edge(rng), f64_edge(rng)]
    } else {
        let l = [f32_edge(rng), f32_edge(rng), f32_edge(rng), f32_edge(rng)];
        [
            l[0] as u64 | (l[1] as u64) << 32,
            l[2] as u64 | (l[3] as u64) << 32,
        ]
    }
}

/// A case's starting data and state.
fn case_input(rng: &mut Rng) -> (Vec<u8>, testkit::Snap) {
    let mut data = vec![0u8; 4096];
    let mut snap = testkit::random_snap(rng, data.len() as u64);
    for k in 0..16 {
        snap.xmm[k] = xmm_edge(rng);
    }
    for k in 0..4 {
        let v = xmm_edge(rng);
        let o = 0x140 + 16 * k;
        data[o..o + 8].copy_from_slice(&v[0].to_le_bytes());
        data[o + 8..o + 16].copy_from_slice(&v[1].to_le_bytes());
    }
    for k in 0..4 {
        let o = 0x170 + 4 * k;
        data[o..o + 4].copy_from_slice(&f32_edge(rng).to_le_bytes());
    }
    // a 16-bit bit-scan source: zero a quarter of the time
    let w: u16 = if rng.below(4) == 0 {
        0
    } else {
        rng.u64() as u16
    };
    data[0x140..0x142].copy_from_slice(&w.to_le_bytes());
    if rng.below(4) == 0 {
        snap.gpr[1] &= !0xffff;
    }
    if rng.below(8) == 0 {
        snap.gpr[1] = 0;
    }
    // CMPXCHG16B operands at RSI + 0x20 / 0x30: equal to RDX:RAX half the time
    for o in [0x120usize, 0x130] {
        let (lo, hi) = if rng.below(2) == 0 {
            (snap.gpr[0], snap.gpr[2])
        } else {
            (
                rng.u64(),
                if rng.below(2) == 0 {
                    snap.gpr[2]
                } else {
                    rng.u64()
                },
            )
        };
        data[o..o + 8].copy_from_slice(&lo.to_le_bytes());
        data[o + 8..o + 16].copy_from_slice(&hi.to_le_bytes());
    }
    // MXCSR: masked, flags clear, any RC; FTZ/DAZ off (not modelled, x86-emulator.md 10.15)
    let mx: u32 = 0x1f80 | (rng.below(4) as u32) << 13;
    data[0x1f0..0x1f4].copy_from_slice(&mx.to_le_bytes());
    // a second MXCSR with flags set (LDMXCSR then STMXCSR)
    // (round to nearest: MXCSR's RC is not modelled for float results, x86-emulator.md 10.15)
    let mx2: u32 = 0x1f80 | (rng.below(64) as u32);
    data[0x1f4..0x1f8].copy_from_slice(&mx2.to_le_bytes());
    // x87 control word: all masked; 24- or 53-bit precision (64-bit precision's inexact results
    // take the interpreter, x86-emulator.md 10.28) and any rounding control
    let pc = [0u16, 2][rng.below(2) as usize];
    let cw: u16 = 0x7f
        | pc << 8
        | (if rng.below(3) == 0 {
            rng.below(4) as u16
        } else {
            0
        }) << 10;
    data[0x1f8..0x1fa].copy_from_slice(&cw.to_le_bytes());
    (data, snap)
}

fn modes() -> Vec<(&'static str, Mode, Config)> {
    vec![
        ("interp", Mode::Interp, Config::default()),
        ("jit", Mode::Jit, Config::default()),
        (
            "jit-rcpc-de",
            Mode::Jit,
            Config {
                tso: Tso::Rcpc,
                exact_de: true,
                ..Config::default()
            },
        ),
        (
            "jit-avxq",
            Mode::Jit,
            Config {
                avxq: vmmate_x86::jit::AVXQ_ALL,
                native_forms: true,
                ycache_loop: true,
                ..Config::default()
            },
        ),
    ]
}

#[test]
fn game_forms_match_rosetta() {
    let _g = testkit::lock();
    let Some(mut oracle) = GoldenOracle::start("game_forms") else {
        eprintln!("SKIP: x86 oracle not available");
        return;
    };
    HELPER_PROFILE.store(true, Ordering::SeqCst);
    let x87_helpers = || -> u64 {
        helper_profile()
            .iter()
            .filter(|e| e.0.starts_with("X87(") && !e.0.starts_with("X87(1328)"))
            .map(|e| e.1)
            .sum()
    };
    let mut failures = Vec::new();
    let mut runs = 0;
    for (fi, &(name, form, flags)) in FORMS.iter().enumerate() {
        let helpers_before = x87_helpers();
        // Rosetta flips the sign of a NaN taken from the subtrahend in the SSE3 horizontal and
        // add-subtract forms (x86 keeps it; tests/nan_hops.rs): reproduced for this form, whose
        // NaN results the JIT leaves to the interpreter
        vmmate_x86::interp::ROSETTA_HOP_NAN_QUIRK.store(name == "addsub", Ordering::Relaxed);
        let code = testkit::assemble(&format!("{PRE} {form} {POST}"))
            .unwrap_or_else(|e| panic!("{name}: {e}"))
            .text;
        for seed in 1..=300u64 {
            let mut rng = Rng((seed + 1000 * fi as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15));
            let (mut data, snap) = case_input(&mut rng);
            if !(name.contains("2dq") || name.contains("2si") || name == "round_rc") {
                // MXCSR's RC reaches only the integer conversions: SSE arithmetic and
                // narrowing round to nearest (not modelled, x86-emulator.md 10.15)
                data[0x1f1] &= !0x60;
            }
            if name == "x87_ties" {
                // 24-bit precision, nearest: a with a 24-bit significand plus or times a value
                // that lands at, just above or just below (beyond the double's precision: the
                // double rounding trap) half a 24-bit unit
                data[0x1f8..0x1fa].copy_from_slice(&0x007fu16.to_le_bytes());
                let e = rng.below(20) as i32 - 10;
                let a = (1.0 + rng.below(1 << 23) as f64 / (1u64 << 23) as f64) * 2f64.powi(e);
                let half = 2f64.powi(e - 24);
                let tweak = [
                    0.0,
                    2f64.powi(-60),
                    -2f64.powi(-60),
                    2f64.powi(-50),
                    -2f64.powi(-50),
                ];
                let odd = [1.0, 3.0][rng.below(2) as usize];
                let b = half * (1.0 + *rng.pick(&tweak)) * odd;
                let m = 1.0 + 2f64.powi(-24) * (1.0 + *rng.pick(&tweak));
                for (o, v) in [(0x148usize, a), (0x150, b), (0x158, m)] {
                    data[o..o + 8].copy_from_slice(&v.to_bits().to_le_bytes());
                }
            }
            if name == "pvshift" {
                // shift counts per dword: in range, at and above the lane widths, with a low byte
                // that alone would be a small (or negative) count; the qword counts' high
                // dwords zero
                let pick = [
                    0u32,
                    1,
                    5,
                    31,
                    32,
                    33,
                    63,
                    64,
                    65,
                    0x80,
                    0xff,
                    0x100,
                    0x103,
                    0x8000_0001,
                    0xffff_ffff,
                ];
                for k in 0..16 {
                    let v = if k >= 8 && k % 2 == 1 {
                        0
                    } else if rng.below(3) == 0 {
                        rng.below(70) as u32
                    } else {
                        *rng.pick(&pick)
                    };
                    data[0x1a0 + 4 * k..0x1a4 + 4 * k].copy_from_slice(&v.to_le_bytes());
                }
            }
            if name == "xlat" {
                // XLAT's table (RSI + 0x200): random bytes, so a wrong index shows
                for b in data[0x300..0x400].iter_mut() {
                    *b = rng.u64() as u8;
                }
            }
            if name == "x87_arith" {
                // operands of moderate magnitude, or specials, under every rounding control
                // (exact since emu-3, x86-emulator.md 10.28)
                let moderate = |rng: &mut Rng| -> f64 {
                    match rng.below(8) {
                        0 => *rng.pick(&[0.0, -0.0, f64::INFINITY, f64::NAN, -1.5, 2.0]),
                        _ => {
                            let m = f64::from_bits(0x3ff0_0000_0000_0000 | (rng.u64() >> 12));
                            let e = rng.below(80) as i32 - 40;
                            let s = if rng.below(2) == 0 { 1.0 } else { -1.0 };
                            s * m * 2f64.powi(e)
                        }
                    }
                };
                for o in [0x148usize, 0x150, 0x158] {
                    data[o..o + 8].copy_from_slice(&moderate(&mut rng).to_bits().to_le_bytes());
                }
                for o in [0x170usize, 0x174, 0x178] {
                    let v = (moderate(&mut rng) as f32).to_bits();
                    data[o..o + 4].copy_from_slice(&v.to_le_bytes());
                }
            }
            let mut want = oracle.run(&code, &data, &snap).expect("oracle");
            let mut interp: Option<(testkit::Snap, Vec<u8>)> = None;
            for (mname, mode, cfg) in modes() {
                let case = Case {
                    name,
                    code: &code,
                    data: &data,
                    snap,
                    flag_mask: flags,
                };
                runs += 1;
                let mut got = match testkit::run_emulated(&case, mode, cfg) {
                    Ok(g) => g,
                    Err(f) => {
                        failures.push(format!("{name} seed {seed} [{mname}]: fault {f:?}"));
                        continue;
                    }
                };
                // without exact DE the JIT leaves MXCSR.DE alone (Config::exact_de;
                // run_emulated marks the snapshot): not compared in the stored copy either
                if got.0.mxcsr & testkit::NO_DE != 0 {
                    for o in [0x4f0, 0x420, 0x424] {
                        got.1[o] = (got.1[o] & !2) | (want.1[o] & 2);
                    }
                }
                if name.starts_with("x87") {
                    // FNSAVE's instruction and operand pointers (not modelled) and the
                    // register images (empty registers keep stale contents; the results are
                    // compared through the stores and the tag word)
                    got.1[0x50c..0x56c].copy_from_slice(&want.1[0x50c..0x56c]);
                    // the JIT's x87 code may add the flags it raises to MXCSR's (a known
                    // deviation, x86-emulator.md 10.19): accepted as a superset
                    let (w, g) = (want.0.mxcsr & 0x3f, got.0.mxcsr & 0x3f);
                    if g & w == w {
                        got.0.mxcsr = (got.0.mxcsr & !0x3f) | w;
                        got.1[0x4f0..0x4f4].copy_from_slice(&want.1[0x4f0..0x4f4]);
                    }
                }
                if name == "x87_arith" {
                    // C1 and UE of results beyond the double exponent range differ from
                    // hardware (crate::x87's precision model): taken from the interpreter,
                    // which the JIT must then match exactly
                    match &interp {
                        None => {
                            for o in [0x4f4, 0x504] {
                                want.1[o] = (want.1[o] & !0x10) | (got.1[o] & 0x10);
                                want.1[o + 1] = (want.1[o + 1] & !0x02) | (got.1[o + 1] & 0x02);
                            }
                            interp = Some(got.clone());
                        }
                        Some(i) => {
                            let d = testkit::diff(i, &got, flags);
                            if !d.is_empty() {
                                failures
                                    .push(format!("{name} seed {seed} [{mname} vs interp]:\n{d}"));
                            }
                        }
                    }
                }
                let d = testkit::diff(&want, &got, flags);
                if !d.is_empty() {
                    failures.push(format!("{name} seed {seed} [{mname}]:\n{d}"));
                }
            }
        }
        if name == "x87_ties" {
            // every tie, near tie and double-rounding case ran in generated code (only the
            // FNSAVE that brings the state out takes the helper)
            assert_eq!(x87_helpers(), helpers_before, "{:?}", helper_profile());
        }
    }
    vmmate_x86::interp::ROSETTA_HOP_NAN_QUIRK.store(false, Ordering::Relaxed);
    let mut per: Vec<(String, usize)> = Vec::new();
    for f in &failures {
        let k = f.split(" seed").next().unwrap_or("").to_string()
            + f.split(']')
                .next()
                .unwrap_or("")
                .rsplit('[')
                .next()
                .unwrap_or("");
        match per.iter_mut().find(|e| e.0 == k) {
            Some(e) => e.1 += 1,
            None => per.push((k, 1)),
        }
    }
    assert!(
        failures.is_empty(),
        "{} of {runs} differ ({per:?}):\n{}",
        failures.len(),
        failures[..failures.len().min(8)].join("\n")
    );
}

/// Helper calls per form name in a JIT run of `body` (a loop) from a fixed state.
fn helpers_in(body: &str, names: &[&str]) -> Vec<(String, u64)> {
    HELPER_PROFILE.store(true, Ordering::SeqCst);
    let count = || -> Vec<(String, u64)> {
        let p = helper_profile();
        names
            .iter()
            .map(|n| {
                (
                    n.to_string(),
                    p.iter()
                        .filter(|(k, _)| k.starts_with(n))
                        .map(|e| e.1)
                        .sum::<u64>(),
                )
            })
            .collect()
    };
    let before = count();
    let code = testkit::assemble(body).expect("assemble").text;
    let mut rng = Rng(7);
    let (mut data, mut snap) = case_input(&mut rng);
    // nearest rounding, 24-bit x87 precision (Direct3D 9), ordinary operands
    data[0x1f0..0x1f4].copy_from_slice(&0x1f80u32.to_le_bytes());
    data[0x1f8..0x1fa].copy_from_slice(&0x007fu16.to_le_bytes());
    for k in 0..4 {
        let o = 0x140 + 16 * k;
        data[o..o + 8].copy_from_slice(&(1.25f64 + k as f64).to_bits().to_le_bytes());
        data[o + 8..o + 16].copy_from_slice(&(-3.75f64 * k as f64).to_bits().to_le_bytes());
    }
    for k in 0..4 {
        let o = 0x170 + 4 * k;
        data[o..o + 4].copy_from_slice(&(0.1f32 + k as f32).to_bits().to_le_bytes());
    }
    for k in 0..16 {
        snap.xmm[k] = [(0.3f64 * k as f64).to_bits(), 2.5f32.to_bits() as u64];
    }
    let case = Case {
        name: "loop",
        code: &code,
        data: &data,
        snap,
        flag_mask: 0,
    };
    testkit::run_emulated(&case, Mode::Jit, Config::default()).expect("run");
    let after = count();
    before
        .iter()
        .zip(after)
        .map(|(b, a)| (a.0, a.1 - b.1))
        .collect()
}

#[test]
fn game_forms_skip_the_helper() {
    let _g = testkit::lock();
    let body = format!(
        "{PRE} mov $200,%r13d; 1: bsr %cx,%ax; bsf 0x40(%rsi),%dx; bsr %ecx,%r9d; \
         cmp %r11,%r12; bsr %cx,%r10w; adc $0,%r11; \
         cvtps2pd %xmm1,%xmm0; cvtps2pd 0x48(%rsi),%xmm2; cvtpd2ps %xmm3,%xmm4; \
         cvtpd2ps 0x50(%rsi),%xmm5; cvtps2dq %xmm6,%xmm7; cvttps2dq 0x60(%rsi),%xmm8; \
         cvtpd2dq %xmm9,%xmm10; cvttpd2dq 0x50(%rsi),%xmm11; cvtsd2si %xmm1,%eax; \
         movabs $0x3380000000000000,%rax; mov %rax,0x10(%rdi); fldl 0x10(%rdi); \
         fstps 0x18(%rdi); movabs $0x7e00000000000000,%rax; mov %rax,0x10(%rdi); \
         fldl 0x10(%rdi); fstps 0x18(%rdi); \
         mov 0x20(%rsi),%rax; mov 0x28(%rsi),%rdx; lea 1(%rax),%rbx; mov %rdx,%rcx; \
         lock cmpxchg16b 0x20(%rsi); cmpxchg16b 0x20(%rsi); rdtsc; \
         movq %r13,%xmm12; psllw %xmm12,%xmm13; psrad %xmm12,%xmm14; psrlq 0x40(%rsi),%xmm15; \
         flds 0x70(%rsi); fadds 0x74(%rsi); fmuls 0x78(%rsi); fstps 0x0(%rdi); \
         fldl 0x50(%rsi); fsqrt; fdivs 0x7c(%rsi); fstps 0x4(%rdi); \
         dec %r13d; jnz 1b {POST}"
    );
    let n = helpers_in(
        &body,
        &[
            "Bsr",
            "Bsf",
            "Cvtps2pd",
            "Cvtpd2ps",
            "Cvtps2dq",
            "Cvtpd2dq",
            "Cvtf2si",
            "Cmpxchg8b16",
            "Rdtsc",
            "X87(",
            "Ldmxcsr",
            "Stmxcsr",
            "Pi(Sh",
            "Pi(Sar",
        ],
    );
    assert!(n.iter().all(|e| e.1 == 0), "{n:?}");
}

/// A directed MXCSR rounding sends the non-truncating integer conversions to the
/// interpreter (which rounds by RC); the truncating ones stay translated.
#[test]
fn directed_rounding_takes_the_interpreter() {
    let _g = testkit::lock();
    let body = "movl $0x3f80,0xf0(%rsi); ldmxcsr 0xf0(%rsi); mov $10,%r13d; \
        1: cvtps2dq %xmm6,%xmm7; cvttps2dq %xmm6,%xmm8; dec %r13d; jnz 1b";
    let n = helpers_in(body, &["Cvtps2dq(false)", "Cvtps2dq(true)"]);
    // (Config::simd_lower, on under VMMATE_X86_LEVERS_FORCE=simdlower: FRINT32X rounds by
    // FPCR, which holds MXCSR.RC, so the directed forms stay translated too)
    let lowered = std::env::var("VMMATE_X86_LEVERS_FORCE")
        .is_ok_and(|v| v.split(',').any(|n| n.trim() == "simdlower"))
        && vmmate_x86::jit::has_frintts();
    assert_eq!(n[0].1, if lowered { 0 } else { 10 }, "{n:?}");
    assert_eq!(n[1].1, 0, "{n:?}");
}

/// The emu-3 forms (x86-emulator.md 10.28) in a loop make no helper call: LAHF after a
/// producer of an earlier block and after a CMP, XLAT, RCR/RCL r32, MUL/IMUL r/m8, ROUNDSD,
/// ROUNDPS and VROUNDPS, CVTPI2PS/CVTPS2PI, and the x87 m32 forms with FCOM, FCOMIP and
/// FUCOMIP under RC = toward zero (some games run their x87 code under a directed RC).
#[test]
fn emu3_forms_skip_the_helper() {
    let _g = testkit::lock();
    let body = format!(
        "{PRE} movw $0x0e7f,0xf8(%rdi); fldcw 0xf8(%rdi); mov $200,%r13d; lea 0x80(%rsi),%rbx; \
         1: lahf; mov %r13d,%eax; xlat; cmp %r11,%r12; lahf; rcr $3,%edx; mov $5,%ecx; \
         rcl %cl,%r9d; mul %cl; imulb 0x40(%rsi); roundsd $9,%xmm1,%xmm0; roundps $10,%xmm3,%xmm4; \
         vroundps $11,%ymm3,%ymm5; movq %rcx,%mm1; cvtpi2ps %mm1,%xmm6; cvtps2pi %xmm2,%mm2; \
         emms; flds 0x70(%rsi); fmuls 0x74(%rsi); fadds 0x78(%rsi); fsubs 0x7c(%rsi); \
         fcoms 0x70(%rsi); fnstsw %ax; fld %st(0); fcomip %st(1),%st; fildl 0x40(%rsi); \
         fucomip %st(1),%st; fdivs 0x74(%rsi); fstps 0x0(%rdi); \
         dec %r13d; jnz 1b {POST}"
    );
    let n = helpers_in(
        &body,
        &[
            "Lahf", "Xlat", "Rcr", "Rcl", "Mul", "Imul1", "Round", "V.Round", "Cvtpi", "X87(",
        ],
    );
    assert!(n.iter().all(|e| e.1 == 0), "{n:?}");
}

/// The emu-4 forms (x86-emulator.md 10.31) in a loop make no helper call: PSADBW/VPSADBW,
/// PMADDUBSW/VPMADDUBSW, ADDSUBPD/PS and their VEX forms, BZHI (CF read), DIV r64 with RDX
/// below the divisor, ROUNDSD/PS with PE reported and with MXCSR's RC (nearest), SHRD r32 with
/// CF read.
#[test]
fn emu4_forms_skip_the_helper() {
    let _g = testkit::lock();
    let body = format!(
        "{PRE} mov $200,%r13d; 1: psadbw %xmm1,%xmm0; vpsadbw %ymm2,%ymm3,%ymm4; \
         pmaddubsw 0x40(%rsi),%xmm5; vpmaddubsw %ymm6,%ymm7,%ymm8; addsubpd %xmm1,%xmm9; \
         vaddsubps %ymm2,%ymm3,%ymm10; mov %r13d,%eax; bzhi %rax,%r11,%r12; adc $0,%r12; \
         mov %r13,%rax; mov $7,%edx; mov $0x123456789,%rcx; div %rcx; roundsd $4,%xmm1,%xmm11; \
         roundps $1,%xmm3,%xmm12; vroundsd $2,%xmm1,%xmm13,%xmm14; \
         shrd $3,%ecx,%r9d; adc $0,%r9d; dec %r13d; jnz 1b {POST}"
    );
    let n = helpers_in(
        &body,
        &[
            "Sadbw",
            "Pmaddubsw",
            "Addsub",
            "Bzhi",
            "Div",
            "Round",
            "V.Round",
            "Shrd",
        ],
    );
    assert!(n.iter().all(|e| e.1 == 0), "{n:?}");
}

/// The emu-5 forms (x86-emulator.md 10.34) in a loop make no helper call: VCVTPD2PS xmm and
/// ymm, VPBROADCASTB/W, ANDN (flags read), MULX, VPSLLVD/VPSRLVQ/VPSRAVD, MOVBE, POPCNT, PTEST
/// and VPTEST.
#[test]
fn emu5_forms_skip_the_helper() {
    let _g = testkit::lock();
    let body = format!(
        "{PRE} mov $200,%r13d; 1: vcvtpd2ps %xmm1,%xmm0; vcvtpd2psy 0x40(%rsi),%xmm2; \
         vpbroadcastb %xmm3,%xmm4; vpbroadcastw 0x40(%rsi),%ymm5; andn %rcx,%rdx,%rax; \
         andn 0x40(%rsi),%r9d,%r10d; adc $0,%r10; mulx %rcx,%r11,%r12; \
         mulx 0x40(%rsi),%r14d,%r15d; vpsrlvq %xmm6,%xmm7,%xmm8; vpsllvd %ymm6,%ymm7,%ymm9; \
         vpsravd 0x40(%rsi),%xmm7,%xmm10; movbe 0x40(%rsi),%eax; movbe %rax,0x20(%rdi); \
         popcnt %ecx,%ebx; adc $0,%ebx; ptest %xmm1,%xmm2; vptest %ymm3,%ymm4; setz %bl; \
         dec %r13d; jnz 1b {POST}"
    );
    let n = helpers_in(
        &body,
        &[
            "V.Cvtpd2ps",
            "V.Vbcast",
            "V.Andn",
            "V.Mulx",
            "V.P4(",
            "Movbe",
            "Popcnt",
            "Ptest",
            "V.Ptest",
        ],
    );
    assert!(n.iter().all(|e| e.1 == 0), "{n:?}");
}

/// The emu-7 forms (x86-emulator.md 10.37) in a loop make no helper call: VTESTPS/PD xmm, ymm
/// and m256, LZCNT r32/r64/m, RORX r32/r64/m, VPINSRW r32/m16, VPERMILPD by immediate and by
/// vector.
#[test]
fn emu7_forms_skip_the_helper() {
    let _g = testkit::lock();
    let body = format!(
        "{PRE} mov $200,%r13d; 1: vtestps %xmm1,%xmm2; setz %bl; vtestps %ymm3,%ymm4; adc $0,%ebx; \
         vtestpd 0x40(%rsi),%xmm5; vtestpd 0x40(%rsi),%ymm6; setc %bl; lzcnt %rcx,%rax; \
         lzcnt 0x40(%rsi),%r9d; adc $0,%r9d; rorx $5,%rcx,%r10; rorx $3,0x40(%rsi),%r11d; \
         vpinsrw $3,%ecx,%xmm1,%xmm7; vpinsrw $1,0x40(%rsi),%xmm8,%xmm8; \
         vpermilpd $1,%xmm1,%xmm9; vpermilpd $5,%ymm2,%ymm10; vpermilpd %ymm1,%ymm2,%ymm11; \
         vpermilpd 0x40(%rsi),%xmm3,%xmm12; dec %r13d; jnz 1b {POST}"
    );
    let n = helpers_in(
        &body,
        &["V.Ptest", "Lzcnt", "V.Rorx", "V.Pinsrw", "V.Vpermil"],
    );
    assert!(n.iter().all(|e| e.1 == 0), "{n:?}");
}

/// The emu-7 render forms (x86-emulator.md 10.37) in a loop make no helper call: VCVTPH2PS xmm,
/// ymm and m, VCVTPS2PH by imm8 0 and 4 (MXCSR.RC nearest) to a register and to memory,
/// VCVTTPS2DQ xmm/ymm, VHADDPS/PD xmm/ymm (finite operands).
#[test]
fn emu7_render_forms_skip_the_helper() {
    let _g = testkit::lock();
    let body = format!(
        "{PRE} mov $200,%r13d; 1: vcvtph2ps %xmm1,%xmm2; vcvtph2ps 0x40(%rsi),%ymm3; \
         vcvtph2ps 0x48(%rsi),%xmm4; vcvtps2ph $4,%xmm2,%xmm5; vcvtps2ph $0,%ymm3,%xmm6; \
         vcvtps2ph $4,%xmm2,0x40(%rdi); vcvttps2dq %xmm2,%xmm7; vcvttps2dq 0x40(%rsi),%ymm8; \
         vhaddps %xmm4,%xmm4,%xmm9; vhaddps 0x40(%rsi),%ymm3,%ymm10; vhaddpd %xmm4,%xmm4,%xmm11; \
         dec %r13d; jnz 1b {POST}"
    );
    let n = helpers_in(
        &body,
        &["V.Cvtph2ps", "V.Cvtps2ph", "V.Cvtps2dq", "V.Vx(Hadd"],
    );
    assert!(n.iter().all(|e| e.1 == 0), "{n:?}");
}

/// POPCNT r32 counts its source's low dword only, whatever the upper half of the source
/// register (or the bytes after an m32) holds, and writes the destination zero-extended; ZF is
/// set for a zero count (emu-6, x86-emulator.md 10.35). A value check by construction: the
/// goldens' random GPRs seldom make a dropped `w` register width visible in the count alone.
#[test]
fn popcnt32_ignores_the_upper_source_bits() {
    let _g = testkit::lock();
    let src = "popcnt %ecx,%eax; setz %r8b; popcnt %edx,%edx; setz %r9b; \
               popcnt 0x40(%rsi),%r10d; setz %r11b; popcnt %r12d,%r13d; setz %r14b";
    let code = testkit::assemble(src).expect("assemble").text;
    for (k, &(rcx, rdx, m, r12)) in [
        (
            0xffff_ffff_0000_0001u64,
            0xffff_ffff_0000_0000u64,
            0xffff_ffff_0000_0003u64,
            0x8000_0000_0000_0000u64,
        ),
        (
            0x8000_0000_ffff_ffff,
            0x0000_0001_8000_0000,
            0x1234_5678_0000_0000,
            0xffff_ffff_ffff_ffff,
        ),
        (
            0x0000_0001_0000_0000,
            0xdead_beef_7fff_ffff,
            0,
            0x7fff_ffff_0000_0001,
        ),
    ]
    .iter()
    .enumerate()
    {
        let mut rng = Rng(9 + k as u64);
        let (mut data, mut snap) = case_input(&mut rng);
        snap.gpr[1] = rcx;
        snap.gpr[2] = rdx;
        snap.gpr[12] = r12;
        // destinations with every bit set: the results' upper halves must come out zero
        for r in [0, 10, 13] {
            snap.gpr[r] = u64::MAX;
        }
        // RSI = data + 0x100
        data[0x140..0x148].copy_from_slice(&m.to_le_bytes());
        let count = |v: u64| (v as u32).count_ones() as u64;
        let want = [
            (0, count(rcx)),
            (8, (count(rcx) == 0) as u64),
            (2, count(rdx)),
            (9, (count(rdx) == 0) as u64),
            (10, count(m)),
            (11, (count(m) == 0) as u64),
            (13, count(r12)),
            (14, (count(r12) == 0) as u64),
        ];
        for (mname, mode, cfg) in modes() {
            let case = Case {
                name: "popcnt32",
                code: &code,
                data: &data,
                snap,
                flag_mask: 0,
            };
            let got = testkit::run_emulated(&case, mode, cfg)
                .unwrap_or_else(|f| panic!("popcnt32 case {k} [{mname}]: fault {f:?}"));
            for &(r, v) in &want {
                // (SETcc writes the low byte only)
                let g = if matches!(r, 8 | 9 | 11 | 14) {
                    got.0.gpr[r] & 0xff
                } else {
                    got.0.gpr[r]
                };
                assert_eq!(
                    g, v,
                    "popcnt32 case {k} [{mname}]: r{r} = {g:#x}, want {v:#x}"
                );
            }
        }
    }
}

/// Legacy PTEST's m128 must be 16-byte aligned (#GP otherwise, as every legacy SSE m128 operand
/// but the string compares'); VPTEST's m128 and m256 need no alignment (review finding).
#[test]
fn ptest_alignment() {
    let _g = testkit::lock();
    for (form, faults) in [
        ("ptest 0x48(%rsi),%xmm1", true),
        ("ptest 0x50(%rsi),%xmm1", false),
        ("vptest 0x48(%rsi),%xmm1", false),
        ("vptest 0x44(%rsi),%ymm1", false),
    ] {
        let code = testkit::assemble(form).expect("assemble").text;
        let mut rng = Rng(5);
        let (data, snap) = case_input(&mut rng);
        for (mname, mode, cfg) in modes() {
            let case = Case {
                name: form,
                code: &code,
                data: &data,
                snap,
                flag_mask: 0,
            };
            let r = testkit::run_emulated(&case, mode, cfg);
            if faults {
                assert!(
                    matches!(r, Err(Fault::GeneralProtection)),
                    "{form} [{mname}]: {:?}",
                    r.map(|_| ())
                );
            } else {
                assert!(r.is_ok(), "{form} [{mname}]: {:?}", r.map(|_| ()));
            }
        }
    }
}

/// CMPXCHG16B's operand must be 16-byte aligned (#GP otherwise), locked or not.
#[test]
fn cmpxchg16b_misaligned_faults() {
    let _g = testkit::lock();
    for form in ["lock cmpxchg16b 0x28(%rsi)", "cmpxchg16b 0x18(%rsi)"] {
        let code = testkit::assemble(form).expect("assemble").text;
        let mut rng = Rng(3);
        let (data, snap) = case_input(&mut rng);
        for (mname, mode, cfg) in modes() {
            let case = Case {
                name: form,
                code: &code,
                data: &data,
                snap,
                flag_mask: 0,
            };
            let r = testkit::run_emulated(&case, mode, cfg);
            assert!(
                matches!(r, Err(Fault::GeneralProtection)),
                "{form} [{mname}]: {:?}",
                r.map(|_| ())
            );
        }
    }
}

/// PCMPESTRI/M and PCMPISTRI/M take unaligned memory operands without #GP (the SSE4.2 string
/// compares are the exception to legacy SSE's 16-byte rule). A 32-bit program that compared an
/// unaligned string this way failed (docs/compat/games-steam.md):
/// the emulator raised #GP (STATUS_PRIVILEGED_INSTRUCTION) there. The memory form must give the
/// register form's result at every misalignment, in the interpreter and the JIT.
#[test]
fn pcmpstr_takes_unaligned_memory() {
    let _g = testkit::lock();
    for op in ["pcmpistri", "pcmpistrm", "pcmpestri", "pcmpestrm"] {
        for imm in [0x0c, 0x00, 0x08, 0x44, 0x1a] {
            for off in [0x40, 0x41, 0x47, 0x4c, 0x4f] {
                let len = "mov $5,%eax; mov $13,%edx;";
                let mem = format!(
                    "{len} movdqu {off:#x}(%rsi),%xmm1; {op} ${imm:#x},{off:#x}(%rsi),%xmm2"
                );
                let reg = format!("{len} movdqu {off:#x}(%rsi),%xmm1; {op} ${imm:#x},%xmm1,%xmm2");
                let cm = testkit::assemble(&mem).expect("assemble").text;
                let cr = testkit::assemble(&reg).expect("assemble").text;
                let mut rng = Rng(11 + off as u64);
                let (mut data, snap) = case_input(&mut rng);
                // short strings: NULs inside the 16 bytes for the implicit-length forms
                data[0x100 + off + 6] = 0;
                for (mname, mode, cfg) in modes() {
                    let run = |code: &[u8]| {
                        let case = Case {
                            name: op,
                            code,
                            data: &data,
                            snap,
                            flag_mask: 0,
                        };
                        testkit::run_emulated(&case, mode, cfg)
                    };
                    let (m, r) = (run(&cm), run(&cr));
                    let (Ok((ms, _)), Ok((rs, _))) = (&m, &r) else {
                        panic!("{mem} [{mname}]: {:?} / {:?}", m.map(|_| ()), r.map(|_| ()));
                    };
                    let arith = fl::ARITH;
                    assert_eq!(
                        (ms.gpr, ms.xmm, ms.rflags & arith),
                        (rs.gpr, rs.xmm, rs.rflags & arith),
                        "{mem} [{mname}]"
                    );
                }
            }
        }
    }
}

/// Four threads add to one 128-bit counter with LOCK CMPXCHG16B loops in generated code; no
/// increment is lost, and the carry into the high quadword is atomic with the low one.
#[test]
fn cmpxchg16b_is_atomic_between_threads() {
    const SRC: &str = "
        .globl _f
        _f:
        1:
        mov (%rsi),%rax
        mov 8(%rsi),%rdx
        2:
        mov %rax,%rbx
        mov %rdx,%rcx
        add $1,%rbx
        adc $0,%rcx
        lock cmpxchg16b (%rsi)
        jnz 2b
        dec %r8
        jnz 1b
        _fe:
    ";
    let obj = testkit::assemble(SRC).expect("assemble");
    let code = obj.text[obj.sym("f")..obj.sym("fe")].to_vec();
    let counter = Box::new([0u128; 2]);
    // just below a carry into the high quadword
    let start = u64::MAX as u128 - 50_000;
    let line = counter.as_ptr() as u64;
    // SAFETY: the box is 16-byte aligned (u128) and outlives the threads below.
    unsafe { (line as *mut u128).write_volatile(start) };
    let (threads, n) = (4u64, 50_000u64);
    let hs: Vec<_> = (0..threads)
        .map(|_| {
            let code = code.clone();
            std::thread::spawn(move || {
                let mut emu = Emulator::with_config(Mode::Jit, Config::default());
                let base = code.as_ptr() as u64;
                emu.add_exit(base + code.len() as u64);
                let mut cpu = CpuState::new();
                cpu.rip = base;
                cpu.gpr[6] = line;
                cpu.gpr[8] = n;
                // SAFETY: the code reads and writes only the counter.
                let exit = unsafe { emu.run(&mut cpu) };
                assert!(matches!(exit, vmmate_x86::Exit::Boundary(_)), "{exit:?}");
            })
        })
        .collect();
    for h in hs {
        h.join().expect("thread");
    }
    // SAFETY: as above; the threads are done.
    let end = unsafe { (line as *const u128).read_volatile() };
    assert_eq!(end, start + (threads * n) as u128);
    drop(counter);
}

/// RDTSC in generated code reads the interpreter's clock: between two host readings, and
/// increasing from one RDTSC to the next.
#[test]
fn rdtsc_follows_the_interpreters_clock() {
    let _g = testkit::lock();
    let code = testkit::assemble(
        "rdtsc; shl $32,%rdx; or %rdx,%rax; mov %rax,%r8; \
         mov $1000,%ecx; 1: dec %ecx; jnz 1b; \
         rdtsc; shl $32,%rdx; or %rdx,%rax; mov %rax,%r9",
    )
    .expect("assemble")
    .text;
    let mut rng = Rng(11);
    let (data, snap) = case_input(&mut rng);
    for (mname, mode, cfg) in modes() {
        let case = Case {
            name: "rdtsc",
            code: &code,
            data: &data,
            snap,
            flag_mask: 0,
        };
        let t0 = vmmate_x86::interp::rdtsc();
        let (s, _) = testkit::run_emulated(&case, mode, cfg).expect("run");
        let t1 = vmmate_x86::interp::rdtsc();
        let (a, b) = (s.gpr[8], s.gpr[9]);
        assert!(t0 <= a && a <= b && b <= t1, "[{mname}] {t0} {a} {b} {t1}");
    }
}

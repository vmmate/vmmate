//! Shared per-instruction form table for `tests/mutation.rs` and `tests/vra_golden.rs`.

use vmmate_x86::state::fl;

const C: u64 = fl::CF;
const P: u64 = fl::PF;
const A: u64 = fl::AF;
const Z: u64 = fl::ZF;
const S: u64 = fl::SF;
const O: u64 = fl::OF;
const ALL: u64 = C | P | A | Z | S | O;
const LOGIC: u64 = ALL & !A;
const SHIFT: u64 = C | P | Z | S;

/// (AT&T source, the flags defined at its end, the instruction checked (its number; the others
/// only set it up or bring its result out where the check sees it), the survivors allowed: an upper
/// bound at the measured count). The counts are the same in every run and build (debug, release,
/// CARGO_INCREMENTAL=0): no mutant reads x30 or x18 (`mutate_word`), and with the hook on the
/// stubs give the registers Rust code left (entering, after a helper) fixed values
/// (`jit::scrub_for_mutants`); before that, ASLR and the build's code layout decided some
/// mutants (2026-10-19: check.sh's `CARGO_INCREMENTAL=0` build one over a bound, every time).
/// The guest state (x28 and the addresses generated code derives from it) is at a fixed
/// address in the test window, not on the stack (`testkit::run_on`): a mutant that drops a
/// load and reads a leftover state pointer was caught or not with stack ASLR (2026-10-24:
/// `fxch %st(1)`'s `ldr w17, [x28, #0x2a8]` as a NOP, about one run in two).
/// Memory operands address the data area through RBX/RSI/RDI (testkit::random_snap).
pub const FORMS: &[(&str, u64, u8, usize)] = &[
    ("add %rcx,%rax", ALL, 0, 0),
    ("addl $0x7f,%edx", ALL, 0, 0),
    ("sub %r9,%r8", ALL, 0, 0),
    ("adc %ecx,%eax", ALL, 0, 81),
    ("sbb %dl,%al", ALL, 0, 90),
    ("cmp %r10,%r11", ALL, 0, 0),
    ("and %rcx,%rax", LOGIC, 0, 4),
    ("or 0x18(%rbx),%rdx", LOGIC, 0, 7),
    ("xor %eax,0x20(%rsi)", LOGIC, 0, 7),
    ("test %cx,%ax", LOGIC, 0, 11),
    ("addw $0x1234,0x30(%rdi)", ALL, 0, 9),
    ("incl 0x8(%rbx)", ALL, 0, 59),
    ("dec %r12", ALL, 0, 59),
    ("neg %rcx", ALL, 0, 0),
    ("not %r13d", ALL, 0, 0),
    ("shl %cl,%rax", SHIFT, 0, 1),
    ("shr $1,%edx", LOGIC, 0, 0),
    ("sar $5,%r9", SHIFT, 0, 0),
    ("rol %cl,%r8d", C, 0, 23),
    ("shld $7,%rcx,%rax", SHIFT, 0, 1),
    ("imul %rcx,%rax", C | O, 0, 38),
    ("imul $-3,0x10(%rbx),%edx", C | O, 0, 41),
    ("mul %rcx", C | O, 0, 37),
    ("lea 0x10(%rax,%rcx,4),%rdx", ALL, 0, 0),
    ("movzbl %cl,%eax", ALL, 0, 0),
    ("movswq 0x12(%rsi),%r10", ALL, 0, 0),
    ("movslq %ecx,%rax", ALL, 0, 0),
    ("cmovl %rcx,%rax", ALL, 0, 34),
    ("setbe %al", ALL, 0, 28),
    ("xchg %rcx,%rax", ALL, 0, 0),
    // (an aligned operand never reaches the 16-byte granule check's slow side: its CMP and
    // B.HI survive here; the misaligned forms at the end of FORMS reach both sides)
    ("xadd %rdx,0x40(%rbx)", ALL, 0, 8),
    ("cmpxchg %rcx,0x48(%rbx)", ALL, 0, 10),
    ("bswap %r11", ALL, 0, 0),
    ("bt %rcx,%rax", C, 0, 21),
    ("bts $13,%edx", C, 0, 16),
    // (STD first and DF checked: the materialized-flags store must keep RFLAGS' other bits;
    // without it the RFLAGS load and its BIC survived: 5, emu-6)
    ("std; popcnt %rcx,%rax", ALL | fl::DF, 1, 1),
    ("tzcnt %rcx,%rax", C | Z, 0, 19),
    ("lzcnt %ecx,%eax", C | Z, 0, 19),
    ("push %rcx", ALL, 0, 0),
    ("pop %rdx", ALL, 0, 0),
    ("mov %rax,0x50(%rdi)", ALL, 0, 0),
    ("movb $0x5a,0x51(%rdi)", ALL, 0, 0),
    ("addps %xmm1,%xmm0", ALL, 0, 2),
    ("mulpd 0x60(%rbx),%xmm2", ALL, 0, 9),
    ("addsd %xmm3,%xmm4", ALL, 0, 1),
    ("sqrtsd %xmm5,%xmm6", ALL, 0, 1),
    ("minps %xmm7,%xmm8", ALL, 0, 1),
    ("paddd %xmm1,%xmm0", ALL, 0, 0),
    ("pshufb %xmm2,%xmm3", ALL, 0, 1),
    ("pcmpeqb 0x70(%rsi),%xmm4", ALL, 0, 2),
    ("pxor %xmm5,%xmm9", ALL, 0, 0),
    ("unpcklps %xmm6,%xmm7", ALL, 0, 0),
    ("movdqu %xmm1,0x80(%rdi)", ALL, 0, 0),
    ("cvtsi2sd %rcx,%xmm2", ALL, 0, 0),
    ("cvttsd2si %xmm3,%rax", ALL, 0, 1),
    ("comisd %xmm4,%xmm5", ALL, 0, 5),
    ("ucomiss %xmm6,%xmm7", ALL, 0, 5),
    ("pmovmskb %xmm8,%eax", ALL, 0, 0),
    ("div %rcx", 0, 0, 24),
    ("idivl 0x10(%rbx)", 0, 0, 1),
    // (15 since BSR leaves X17 unwritten, so CSET's wrong-register mutants leave
    // the stale X17 behind, 0 = ZF of every nonzero source in the states)
    ("bsr %rcx,%rax", Z, 0, 15),
    // (the AND makes the source zero in a sixth of the states: R14 is an edge value)
    ("and %r14d,%ecx; bsr %cx,%ax", Z, 1, 12),
    ("bsf 0x12(%rsi),%dx", Z, 0, 12),
    ("cvtps2pd %xmm1,%xmm0", ALL, 0, 0),
    ("cvtpd2ps 0x60(%rbx),%xmm2", ALL, 0, 2),
    // (MXCSR with each rounding control in turn: `ldmxcsr 0x390(%rdi)`; two survivors each
    // in the RC test's MXCSR load, equivalent since LDMXCSR's DAZ-alone test leaves MXCSR in
    // x16: jit::fpcr_stub)
    ("ldmxcsr 0x390(%rdi); cvtps2dq %xmm3,%xmm4", ALL, 1, 4),
    ("cvttpd2dq %xmm5,%xmm6", ALL, 0, 10),
    ("ldmxcsr 0x390(%rdi); cvtpd2dq %xmm7,%xmm7", ALL, 1, 18),
    // (RAX equal to the memory operand's low quadword when the producer left SF set, RDX to
    // its high one when it left CF set: a match, or a mismatch in either half)
    (
        "cmovs 0x40(%rbx),%rax; cmovc 0x48(%rbx),%rdx; lock cmpxchg16b 0x40(%rbx)",
        ALL,
        2,
        14,
    ),
    ("cqo", ALL, 0, 0),
    ("cwtl", ALL, 0, 0),
    // (LAHF translated since emu-3: most survivors are the run-time producer dispatch's arms for
    // kinds and sizes these states' producers do not leave, x86-emulator.md 10.28)
    ("lahf", ALL, 0, 105),
    ("sahf", ALL, 0, 61),
    ("pushfq", ALL, 0, 1),
    ("popfq", ALL, 0, 1),
    ("movsb", ALL, 0, 15),
    ("stosq", ALL, 0, 9),
    ("cmpsw", ALL, 0, 29),
    ("lock incq 0x8(%rbx)", ALL, 0, 57),
    ("lock cmpxchg %ecx,0x48(%rbx)", ALL, 0, 14),
    (
        "fldcw 0x380(%rdi); fldl 0x10(%rbx); fstpl 0x20(%rbx); fnsave 0x300(%rdi)",
        ALL,
        1,
        39,
    ),
    // (the arithmetic forms' bounds include the rounding to 24 bits, which these states reach
    // only under control word 0x7f; the 24-bit forms further down check those words)
    (
        "fldcw 0x380(%rdi); fldl 0x10(%rbx); faddl 0x18(%rbx); fstpl 0x20(%rbx); fnsave 0x300(%rdi)",
        ALL,
        2,
        // +1: ArWide add survivors the directed states do not tell apart; a disabled arm fails x87_mxcsr_leak::fadd_overflow
        271,
    ),
    (
        "fldcw 0x380(%rdi); flds 0x10(%rbx); fmuls 0x14(%rbx); fstps 0x20(%rbx); fnsave 0x300(%rdi)",
        ALL,
        2,
        // +48: ArWide mul's range screen, unreachable from m32 operands (x87_mxcsr_leak::fmul_overflow covers it with m64), and F32Wide (fstps_rounds_to_f32_denormal)
        600,
    ),
    (
        "fldcw 0x380(%rdi); fldl 0x10(%rbx); fsqrt; fstpl 0x20(%rbx); fnsave 0x300(%rdi)",
        ALL,
        2,
        101,
    ),
    (
        "fldcw 0x380(%rdi); fildl 0x10(%rbx); fistpl 0x20(%rbx); fnsave 0x300(%rdi)",
        ALL,
        2,
        // +2: FIST exponent screen survivors the directed states do not tell apart; a disabled arm fails x87_mxcsr_leak::fistpl_out_of_range
        73,
    ),
    (
        "fldcw 0x380(%rdi); fldl 0x10(%rbx); fcompl 0x18(%rbx); fnsave 0x300(%rdi)",
        ALL,
        2,
        264,
    ),
    (
        "fldcw 0x380(%rdi); fldl 0x10(%rbx); fldl 0x18(%rbx); fxch; fsubrp; fistpl 0x20(%rbx); fnsave 0x300(%rdi)",
        ALL,
        3,
        102,
    ),
    (
        "fldcw 0x380(%rdi); fldl 0x10(%rbx); fchs; fnsave 0x300(%rdi)",
        ALL,
        2,
        // +14: the kept-unsupported-encoding check in the cold FCHS path (since
        // these states keep no 80-bit value)
        47,
    ),
    (
        "fldcw 0x380(%rdi); fldl 0x10(%rbx); fldl 0x18(%rbx); fdivrp; fnsave 0x300(%rdi)",
        ALL,
        3,
        // +6: ArWide div, Zdiv survivors the directed states do not tell apart; a disabled arm fails x87_mxcsr_leak::fdivp_and_fmulp_reg, fdiv_by_zero
        151,
    ),
    // 24-bit precision (Direct3D 9's control word, `fldcw 0x388(%rdi)`): the rounding to 24 bits
    // (FNSAVE right after the arithmetic: a store would replace its C1)
    (
        "fldcw 0x388(%rdi); flds 0x10(%rbx); fadds 0x14(%rbx); fnsave 0x300(%rdi)",
        ALL,
        2,
        // +11: ArWide add's 2^1023 screen, unreachable from m32 operands (x87_mxcsr_leak::fadd_overflow covers it with m64)
        607,
    ),
    (
        "fldcw 0x388(%rdi); fldl 0x10(%rbx); fdivl 0x18(%rbx); fnsave 0x300(%rdi)",
        ALL,
        2,
        // +13: ArWide div, Zdiv survivors the directed states do not tell apart; a disabled arm fails x87_mxcsr_leak::fdiv_underflow, fdiv_by_zero
        223,
    ),
    // FSTP m32 of random doubles (random exponents: underflow and overflow too), under the
    // control words of `fldcw 0x38c(%rdi)`: all masked, UE or OE unmasked, 24-bit precision
    (
        "fldcw 0x38c(%rdi); fldl 0x10(%rbx); fstps 0x20(%rbx); fnsave 0x300(%rdi)",
        ALL,
        2,
        // +14: F32Wide survivors the directed states do not tell apart; a disabled arm fails x87_mxcsr_leak::fstps_rounds_to_f32_denormal
        233,
    ),
    // ties at 24 bits: x = 1 + 2^-24 (+ 2^-23 by R15's low bit: the parity) plus y = 0 or
    // +-2^-60 (by R14): an exact tie, or one whose double sum hides the 2^-60 (the double
    // rounding trap: the error's sign decides); with R13's bits 3-5 at 1 or 2, y or x is an
    // infinity or a quiet NaN (R13's bit 2) of R13's sign instead, so the special-operand
    // screen's choice between the operands (CMHI+BIT) decides
    (
        "movabs $0x3ff0000010000000,%rax; mov %r15d,%ecx; and $1,%ecx; shl $29,%rcx; \
         or %rcx,%rax; mov %r14,%rdx; shr $63,%rdx; shl $63,%rdx; \
         movabs $0x3c30000000000000,%r8; or %r8,%rdx; xor %r9d,%r9d; test $2,%r14b; \
         cmovnz %r9,%rdx; movabs $0x7ff0000000000000,%r10; mov %r13,%r11; and $4,%r11d; \
         shl $49,%r11; or %r11,%r10; mov %r13,%r11; shr $63,%r11; shl $63,%r11; \
         or %r11,%r10; mov %r13d,%ecx; and $0x38,%ecx; cmp $8,%ecx; cmove %r10,%rdx; \
         cmp $0x10,%ecx; cmove %r10,%rax; mov %rax,0x10(%rbx); mov %rdx,0x18(%rbx); \
         fldcw 0x388(%rdi); fldl 0x10(%rbx); faddl 0x18(%rbx); fnsave 0x300(%rdi)",
        ALL,
        32,
        // +10: ArWide add's 2^1023 screen; this form builds its operands in registers, so the directed memory states do not reach it (x87_mxcsr_leak::fadd_overflow)
        646,
    ),
    // (at the end: a form's states are seeded by its index)
    // (STMXCSR's PE for a flush under FTZ/DAZ (jit::ue_pe) and LDMXCSR's FPCR stub call and
    // DAZ-alone exit run only under non-default controls, which these states never load: 16
    // and 7 survivors there; the last form kills them)
    ("cvtps2dq %xmm1,%xmm0; stmxcsr 0x20(%rdi)", ALL, 1, 16),
    // (12 since Config::fp_exceptions is on by default: mutants of LDMXCSR's unmasked-class
    // check, which masked words never take, survive; tests/fp_mode.rs checks it)
    ("ldmxcsr 0x394(%rdi); stmxcsr 0x24(%rdi)", ALL, 0, 12),
    // (counts: CL's low 6 bits, so often below the lane width, or the random XMM2)
    (
        "and $0x3f,%ecx; movq %rcx,%xmm1; psrlw %xmm1,%xmm0",
        ALL,
        2,
        7,
    ),
    (
        "and $0x3f,%ecx; movq %rcx,%xmm1; psrad %xmm1,%xmm3",
        ALL,
        2,
        7,
    ),
    ("psllq %xmm2,%xmm4", ALL, 0, 2),
    // YMM upper halves in pool registers (x86-emulator.md 10.25): VINSERTF128 from memory
    // leaves copies, the checked instruction reads them (and writes its own), VEXTRACTF128
    // brings the upper halves out where the check sees them: from the copies first, then
    // after PAUSE (not an integer form: the translator forgets the copies) from the state, so
    // a write-through store left out is seen too
    // (XMM1's low half from 0x200(%rbx): with R13's bits 3-4 at 1 or 2, four signalling or
    // four negative quiet NaN lanes, where a defer screen that drops its select sees zeros)
    (
        "movabs $0x7fa000017fa00001,%r10; movabs $0xffc00000ffc00000,%r9; mov %r13d,%ecx; \
         and $0x18,%ecx; mov 0x200(%rbx),%rax; mov 0x208(%rbx),%rdx; cmp $8,%ecx; \
         cmove %r10,%rax; cmove %r10,%rdx; cmp $0x10,%ecx; cmove %r9,%rax; cmove %r9,%rdx; \
         mov %rax,0x200(%rbx); mov %rdx,0x208(%rbx); movups 0x200(%rbx),%xmm1; \
         vinsertf128 $1,0x60(%rbx),%ymm1,%ymm1; vinsertf128 $1,0x70(%rbx),%ymm2,%ymm2; \
         vaddps %ymm1,%ymm2,%ymm3; vextractf128 $1,%ymm3,0x80(%rdi); \
         pause; vextractf128 $1,%ymm3,0xa0(%rdi)",
        ALL,
        17,
        2,
    ),
    // in-place VFMADD231 on the copies, its escape (NaN addends and results in these states)
    // reloading them, and a copy read after it
    (
        "vinsertf128 $1,0x60(%rbx),%ymm1,%ymm1; vinsertf128 $1,0x70(%rbx),%ymm2,%ymm2; \
         vinsertf128 $1,0x50(%rbx),%ymm3,%ymm3; vfmadd231pd %ymm1,%ymm2,%ymm3; \
         vextractf128 $1,%ymm3,0x80(%rdi); vextractf128 $1,%ymm1,0x90(%rdi); \
         pause; vextractf128 $1,%ymm3,0xa0(%rdi); vextractf128 $1,%ymm1,0xb0(%rdi)",
        ALL,
        3,
        // +2 (defer screen): the screen before the FMA checks the addends, and a
        // NaN addend always makes a NaN result, which the screen after it escapes on, so
        // FCMEQ/BSL mutants of the first screen only move the escape
        12,
    ),
    // a write to one of two registers sharing a copy
    // (with R13's bits 3-4 at 1, the upper half's low lane is an infinity of R13's sign: x - x
    // is then x86's negative QNaN indefinite, not AArch64's positive default NaN; the defer
    // screen's FCMEQ reading V17 for V16 still survives, with that infinity in every state
    // too: its mask keeps the upper NaN, so it is counted, +1 over main's 2)
    (
        "mov 0x60(%rbx),%rax; movabs $0x7ff0000000000000,%r10; mov %r13,%r11; shr $63,%r11; \
         shl $63,%r11; or %r11,%r10; mov %r13d,%ecx; and $0x18,%ecx; cmp $8,%ecx; \
         cmove %r10,%rax; mov %rax,0x60(%rbx); \
         vinsertf128 $1,0x60(%rbx),%ymm1,%ymm1; vmovaps %ymm1,%ymm2; vsubpd %ymm1,%ymm1,%ymm1; \
         vextractf128 $1,%ymm2,0x80(%rdi); vextractf128 $1,%ymm1,0x90(%rdi); \
         pause; vextractf128 $1,%ymm2,0xa0(%rdi); vextractf128 $1,%ymm1,0xb0(%rdi)",
        ALL,
        13,
        3,
    ),
    // integer code between (the copies stay) and the read after it
    (
        "vinsertf128 $1,0x60(%rbx),%ymm1,%ymm1; add %rcx,%rax; vmulps %ymm1,%ymm1,%ymm4; \
         vextractf128 $1,%ymm4,0x80(%rdi); pause; \
         vextractf128 $1,%ymm4,0xa0(%rdi)",
        ALL,
        2,
        // +3 (FMAX's word became FCMEQ+BSL, each with FMAX's 3 survivors): x*x
        // makes no invalid-operation NaN, and a NaN input propagates as on x86, so the
        // escape and the fast path agree and the screen's words only decide the speed
        14,
    ),
    // the zero idiom
    (
        "vinsertf128 $1,0x60(%rbx),%ymm5,%ymm5; vxorps %ymm5,%ymm5,%ymm5; \
         vextractf128 $1,%ymm5,0x80(%rdi); pause; \
         vextractf128 $1,%ymm5,0xa0(%rdi)",
        ALL,
        1,
        2,
    ),
    // a 256-bit store of a copy, and VZEROUPPER's zero copy read by a 256-bit operation
    (
        "vinsertf128 $1,0x60(%rbx),%ymm6,%ymm6; vmovups %ymm6,0x80(%rdi)",
        ALL,
        1,
        0,
    ),
    (
        "vinsertf128 $1,0x60(%rbx),%ymm6,%ymm6; vzeroupper; vaddpd %ymm6,%ymm7,%ymm8; \
         vextractf128 $1,%ymm8,0x80(%rdi); pause; \
         vextractf128 $1,%ymm8,0xa0(%rdi)",
        ALL,
        2,
        // +3 (as for the VMULPS x*x form above): x+x makes no invalid-operation NaN
        17,
    ),
    // legacy forms translated by emu-perf
    ("haddpd %xmm1,%xmm0", ALL, 0, 3),
    ("hsubps 0x60(%rbx),%xmm2", ALL, 0, 4),
    ("pmaddwd %xmm2,%xmm3", ALL, 0, 0),
    ("pmulhw 0x60(%rbx),%xmm4", ALL, 0, 2),
    ("pmulhuw %xmm5,%xmm6", ALL, 0, 0),
    ("insertps $0x5c,%xmm1,%xmm2", ALL, 0, 0),
    ("insertps $0x23,0x64(%rbx),%xmm3", ALL, 0, 0),
    ("pmovsxbw %xmm1,%xmm2", ALL, 0, 0),
    ("pmovzxwq 0x62(%rbx),%xmm3", ALL, 0, 0),
    ("pminsd %xmm1,%xmm2", ALL, 0, 0),
    ("pmulld 0x60(%rbx),%xmm3", ALL, 0, 2),
    ("pmuldq %xmm4,%xmm5", ALL, 0, 0),
    ("packusdw %xmm6,%xmm7", ALL, 0, 1),
    ("pextrd $2,%xmm1,%eax", ALL, 0, 0),
    ("pextrb $9,%xmm2,0x80(%rdi)", ALL, 0, 0),
    ("pinsrq $1,%rcx,%xmm3", ALL, 0, 0),
    ("pinsrb $5,0x61(%rbx),%xmm4", ALL, 0, 0),
    ("extractps $3,%xmm5,%edx", ALL, 0, 0),
    ("blendps $0x5,%xmm1,%xmm2", ALL, 0, 0),
    ("pblendw $0xa3,0x60(%rbx),%xmm3", ALL, 0, 2),
    ("blendvpd %xmm0,%xmm4,%xmm5", ALL, 0, 1),
    ("psignw 0x60(%rbx),%xmm6", ALL, 0, 2),
    // more legacy helper forms (2026-10-21)
    ("crc32q 0x60(%rbx),%rax", ALL, 0, 0),
    ("crc32b %cl,%edx", ALL, 0, 0),
    ("shlx %ecx,%eax,%edx", ALL, 0, 0),
    ("sarx %rcx,0x60(%rbx),%r8", ALL, 0, 0),
    (
        "vinsertf128 $1,0x60(%rbx),%ymm1,%ymm1; vinsertf128 $1,0x70(%rbx),%ymm2,%ymm2; \
         vcvttpd2dq %ymm1,%xmm2; \
         pause; vextractf128 $1,%ymm2,0x80(%rdi)",
        ALL,
        2,
        26,
    ),
    (
        "ldmxcsr 0x390(%rdi); vinsertf128 $1,0x70(%rbx),%ymm4,%ymm4; vcvtpd2dq %xmm3,%xmm4; \
         pause; vextractf128 $1,%ymm4,0x80(%rdi)",
        ALL,
        2,
        17,
    ),
    (
        "vcvtps2pd %xmm1,%ymm2; vextractf128 $1,%ymm2,0x80(%rdi); pause; \
         vextractf128 $1,%ymm2,0xa0(%rdi)",
        ALL,
        0,
        0,
    ),
    (
        "vpmovsxwd 0x60(%rbx),%ymm2; vextractf128 $1,%ymm2,0x80(%rdi); pause; \
         vextractf128 $1,%ymm2,0xa0(%rdi)",
        ALL,
        0,
        0,
    ),
    (
        "vinsertf128 $1,0x60(%rbx),%ymm1,%ymm1; vpermq $0x93,%ymm1,%ymm2; \
         vextractf128 $1,%ymm2,0x80(%rdi); pause; vextractf128 $1,%ymm2,0xa0(%rdi)",
        ALL,
        1,
        1,
    ),
    // emu-next (x86-emulator.md 10.27): x87 special operands (the data's NaN, infinity and
    // denormal edges, as doubles or floats), FPREM/FPREM1, PCMPISTRI, VPERMD/VPERMPS
    (
        "fldcw 0x380(%rdi); flds 0x10(%rbx); fldl 0x18(%rbx); fmulp; fnsave 0x300(%rdi)",
        ALL,
        3,
        // +23: ArWide mul survivors the directed states do not tell apart; a disabled arm fails x87_mxcsr_leak::fdivp_and_fmulp_reg
        252,
    ),
    (
        "fldcw 0x380(%rdi); fldl 0x10(%rbx); fldl 0x18(%rbx); faddp; fnsave 0x300(%rdi)",
        ALL,
        3,
        263,
    ),
    (
        "fldcw 0x380(%rdi); fldl 0x10(%rbx); fdivrl 0x18(%rbx); fnsave 0x300(%rdi)",
        ALL,
        2,
        // +11: ArWide div, Zdiv survivors the directed states do not tell apart; a disabled arm fails x87_mxcsr_leak::fsub_and_rev_overflow, fdiv_by_zero
        136,
    ),
    (
        "fldcw 0x380(%rdi); flds 0x10(%rbx); fnsave 0x300(%rdi)",
        ALL,
        1,
        36,
    ),
    (
        "fldcw 0x380(%rdi); fldl 0x10(%rbx); fstps 0x20(%rbx); fnsave 0x300(%rdi)",
        ALL,
        2,
        // +12: F32Wide survivors the directed states do not tell apart; a disabled arm fails x87_mxcsr_leak::fstps_min_subnormal_f64
        185,
    ),
    (
        "fldcw 0x380(%rdi); fldl 0x10(%rbx); fldl 0x18(%rbx); fstp %st(1); fnsave 0x300(%rdi)",
        ALL,
        3,
        151,
    ),
    (
        "fldcw 0x380(%rdi); fldl 0x10(%rbx); fcoms 0x18(%rbx); fnsave 0x300(%rdi)",
        ALL,
        2,
        248,
    ),
    (
        "fldcw 0x380(%rdi); fldl 0x10(%rbx); fldl 0x18(%rbx); fucompp; fnsave 0x300(%rdi)",
        ALL,
        3,
        364,
    ),
    // (FPREM's operands: the random data's doubles and edges; ST(0) with an exponent near
    // ST(1)'s by the AND/OR below, so most states reach the remainder loop)
    (
        "mov 0x10(%rbx),%rax; mov 0x18(%rbx),%rdx; movabs $0x803fffffffffffff,%rcx; \
         and %rcx,%rax; and %rcx,%rdx; movabs $0x4010000000000000,%rcx; or %rcx,%rax; \
         movabs $0x3fe0000000000000,%rcx; or %rcx,%rdx; mov %rax,0x20(%rbx); mov %rdx,0x28(%rbx); \
         fldcw 0x380(%rdi); fldl 0x28(%rbx); fldl 0x20(%rbx); fprem; fnsave 0x300(%rdi)",
        ALL,
        14,
        76,
    ),
    (
        "fldcw 0x380(%rdi); fldl 0x18(%rbx); fldl 0x10(%rbx); fprem1; fnsave 0x300(%rdi)",
        ALL,
        3,
        69,
    ),
    // (R14/R15, often zero: terminators at varying places; xmm2 a permutation of xmm1's
    // dwords: equal-any hits; xmm5 equal to xmm4 but for one byte)
    (
        "pinsrb $5,%r14d,%xmm1; pshufd $0x1b,%xmm1,%xmm2; pcmpistri $0x00,%xmm2,%xmm1",
        ALL,
        2,
        86,
    ),
    (
        "pinsrw $2,%r14d,%xmm3; pcmpistri $0x45,0x60(%rbx),%xmm3",
        ALL,
        1,
        27,
    ),
    (
        "pinsrb $9,%r15d,%xmm4; movdqa %xmm4,%xmm5; pinsrb $3,%r14d,%xmm5; \
         pcmpistri $0x38,%xmm4,%xmm5",
        ALL,
        3,
        15,
    ),
    // equal ordered (substring search): xmm1 a piece of xmm2 from byte 4 on, cut by R14.
    // (Most survivors change one lane's term of IntRes1, which the instruction's output, the
    // lowest set lane and four flags, cannot show; the oracle and equivalence tests in
    // tests/pcmpistri.rs check every lane through the index directions and polarities.)
    (
        "movdqa %xmm2,%xmm1; psrldq $4,%xmm1; pinsrb $6,%r14d,%xmm1; pcmpistri $0x0c,%xmm2,%xmm1",
        ALL,
        3,
        305,
    ),
    (
        "pinsrb $7,%r14d,%xmm7; vpcmpistri $0x16,%xmm6,%xmm7",
        ALL,
        1,
        54,
    ),
    (
        "vinsertf128 $1,0x60(%rbx),%ymm1,%ymm1; vinsertf128 $1,0x70(%rbx),%ymm2,%ymm2; \
         vpermd %ymm1,%ymm2,%ymm3; vextractf128 $1,%ymm3,0x80(%rdi); pause; \
         vextractf128 $1,%ymm3,0xa0(%rdi)",
        ALL,
        2,
        0,
    ),
    (
        "vinsertf128 $1,0x60(%rbx),%ymm1,%ymm1; vpermps 0x40(%rbx),%ymm1,%ymm1; \
         vextractf128 $1,%ymm1,0x80(%rdi); pause; vextractf128 $1,%ymm1,0xa0(%rdi)",
        ALL,
        1,
        1,
    ),
    // emu-3 (x86-emulator.md 10.28): FCOMI/FUCOMIP, FILD m64 kept only beyond the double,
    // directed rounding and 64-bit precision in the arithmetic (the control words of
    // `fldcw 0x380(%rdi)` include each RC and PC = 64), the exact zero of x - x under RC = down
    (
        "fldcw 0x380(%rdi); fldl 0x10(%rbx); fldl 0x18(%rbx); fucomip %st(1),%st; fnsave 0x300(%rdi)",
        ALL,
        3,
        347,
    ),
    (
        "fldcw 0x380(%rdi); fldl 0x10(%rbx); fldl 0x18(%rbx); fcomi %st(1),%st; fnsave 0x300(%rdi)",
        ALL,
        3,
        342,
    ),
    (
        "fldcw 0x380(%rdi); fildll 0x10(%rbx); fstps 0x20(%rbx); fnsave 0x300(%rdi)",
        ALL,
        1,
        72,
    ),
    (
        "fldcw 0x380(%rdi); fldl 0x10(%rbx); fmull 0x18(%rbx); fnsave 0x300(%rdi)",
        ALL,
        2,
        // +19: ArWide mul survivors the directed states do not tell apart; a disabled arm fails x87_mxcsr_leak::fmul_overflow
        249,
    ),
    (
        "fldcw 0x380(%rdi); fldl 0x10(%rbx); fld %st(0); fsubp; fnsave 0x300(%rdi)",
        ALL,
        3,
        // +3 (the special-operand screen's FMAX became CMHI+BIT, 3 survivors each):
        // x - x screens two equal magnitudes, so whichever the screen keeps is the same
        // +9: ArWide sub survivors the directed states do not tell apart; a disabled arm fails x87_mxcsr_leak::fsub_and_rev_overflow
        668,
    ),
    // kept exact values (a quotient under 64-bit precision) through FLD ST(i), FXCH, FCHS
    (
        "fldcw 0x380(%rdi); fldl 0x10(%rbx); fdivl 0x18(%rbx); fld %st(0); fnsave 0x300(%rdi)",
        ALL,
        3,
        26,
    ),
    (
        "fldcw 0x380(%rdi); fldl 0x18(%rbx); fldl 0x10(%rbx); fdivl 0x18(%rbx); fxch %st(1); \
         fnsave 0x300(%rdi)",
        ALL,
        4,
        27,
    ),
    (
        "fldcw 0x380(%rdi); fldl 0x10(%rbx); fdivl 0x18(%rbx); fchs; fnsave 0x300(%rdi)",
        ALL,
        3,
        // +7: the cold FCHS path's unsupported-encoding check
        18,
    ),
    // emu-3: LAHF after each lazy-flags producer, XLAT, RCL/RCR r32, MUL/IMUL r/m8, ROUNDSD,
    // CVTPI2PS / CVTPS2PI, FCOMIP of special operands
    ("xlat", ALL, 0, 0),
    ("rcr %cl,%eax", C | O, 0, 13),
    ("rcll $5,0x20(%rbx)", C | O, 0, 10),
    ("mul %cl", C | O, 0, 41),
    ("imulb 0x10(%rbx)", C | O, 0, 41),
    ("roundsd $9,%xmm1,%xmm2", ALL, 0, 0),
    ("vroundps $10,%ymm3,%ymm4", ALL, 0, 9),
    ("movq %rcx,%mm1; cvtpi2ps %mm1,%xmm5", ALL, 1, 0),
    // (most survivors: the register's double that only FSAVE images show, MXCSR.RC's check)
    (
        "movq %rcx,%mm0; cvtps2pi %xmm6,%mm2; movq %mm2,0x20(%rdi)",
        ALL,
        1,
        49,
    ),
    // emu-4 (x86-emulator.md 10.31): the transcendentals' kernel, 64-bit precision results
    // kept beside their doubles, compares and narrowing stores of kept values, FST ST(i) with a
    // kept value; PSADBW, PMADDUBSW, ADDSUBPD/PS, BZHI, DIV r64 of a 128-bit dividend, ROUND
    // with PE reported, SHRD with CF read
    (
        "fldcw 0x380(%rdi); fldl 0x10(%rbx); fsin; fnsave 0x300(%rdi)",
        ALL,
        2,
        55,
    ),
    (
        "fldcw 0x380(%rdi); fldl 0x10(%rbx); fsincos; fnsave 0x300(%rdi)",
        ALL,
        2,
        67,
    ),
    (
        "fldcw 0x380(%rdi); fldl 0x10(%rbx); fptan; fnsave 0x300(%rdi)",
        ALL,
        2,
        74,
    ),
    (
        "fldcw 0x380(%rdi); fldl 0x10(%rbx); fmull 0x18(%rbx); fldl 0x10(%rbx); fcom %st(1); \
         fnsave 0x300(%rdi)",
        ALL,
        4,
        // (321 under Config::fp_exceptions, the default: FLDCW's unmask check)
        321,
    ),
    (
        "fldcw 0x380(%rdi); fldl 0x10(%rbx); faddl 0x18(%rbx); fstpl 0x20(%rbx); fnsave 0x300(%rdi)",
        ALL,
        3,
        270,
    ),
    (
        "fldcw 0x380(%rdi); fldl 0x10(%rbx); fmull 0x18(%rbx); fsts 0x20(%rbx); fnsave 0x300(%rdi)",
        ALL,
        3,
        // +11: ArWide mul, F32Wide survivors the directed states do not tell apart; a disabled arm fails x87_mxcsr_leak::fmul_overflow, fsts_rounds_to_f32_denormal
        114,
    ),
    (
        "fldcw 0x380(%rdi); fldl 0x10(%rbx); fmull 0x18(%rbx); fldl 0x10(%rbx); fst %st(1); \
         fnsave 0x300(%rdi)",
        ALL,
        4,
        97,
    ),
    ("psadbw %xmm1,%xmm2", ALL, 0, 0),
    ("pmaddubsw 0x60(%rbx),%xmm3", ALL, 0, 2),
    ("addsubpd %xmm4,%xmm5", ALL, 0, 3),
    (
        "vmovups 0x40(%rbx),%ymm1; vmovups 0x60(%rbx),%ymm2; vaddsubps %ymm1,%ymm2,%ymm3; \
         vextractf128 $1,%ymm3,0x90(%rdi); pause; vextractf128 $1,%ymm3,0xa0(%rdi)",
        ALL,
        2,
        27,
    ),
    ("bzhi %rcx,%rdx,%rax", C | Z | S | O, 0, 3),
    (
        "mov %r15,%rcx; or $1,%rcx; mov %r14,%rdx; and %rcx,%rdx; shr $1,%rdx; div %rcx",
        0,
        5,
        21,
    ),
    ("roundsd $4,%xmm1,%xmm2", ALL, 0, 12),
    ("roundps $1,%xmm3,%xmm4", ALL, 0, 1),
    ("shrd $3,%ecx,%eax", C | Z | S | P, 0, 1),
    // kept 80-bit values of any encoding (FLD m80 of the random data) in a compare; BZHI's
    // flags read by a signed condition (review findings)
    (
        "fldcw 0x380(%rdi); fldt 0x10(%rbx); fldl 0x18(%rbx); fcom %st(1); fnsave 0x300(%rdi)",
        ALL,
        3,
        338,
    ),
    ("bzhi %rcx,%rdx,%rax; setl %r8b; setc %r9b", ALL, 0, 1),
    // emu-5 (x86-emulator.md 10.34): YMM results' upper halves brought out by VEXTRACTF128;
    // shift counts cut to 0..1023 first, so counts on both sides of the lane width occur, and
    // counts whose low byte alone would be in range. Most survivors: the stores that zero a
    // VEX.128 result's upper half (the states' upper halves are zero already; game_forms.rs
    // checks them against Rosetta), the RFLAGS load under the materialized flags (only the
    // arithmetic flags are compared) and lazy-flags operands LOGIC never reads (ANDN)
    ("vcvtpd2ps %xmm1,%xmm2", ALL, 0, 7),
    (
        "vmovupd 0x40(%rbx),%ymm1; vcvtpd2ps %ymm1,%xmm2; vextractf128 $1,%ymm2,0x90(%rdi)",
        ALL,
        1,
        7,
    ),
    ("vpbroadcastb %xmm1,%xmm2", ALL, 0, 6),
    (
        "vpbroadcastw 0x40(%rbx),%ymm3; vextractf128 $1,%ymm3,0x90(%rdi)",
        ALL,
        0,
        3,
    ),
    ("andn %rcx,%rdx,%rax", C | Z | S | O, 0, 6),
    (
        "andn 0x18(%rbx),%r9d,%r10d; setl %r8b; setc %r11b",
        ALL,
        0,
        6,
    ),
    ("mulx %rcx,%r8,%r9", ALL, 0, 0),
    ("mulx 0x18(%rbx),%r10d,%r11d", ALL, 0, 0),
    (
        "vpsrld $22,%xmm1,%xmm1; vpsllvd %xmm1,%xmm2,%xmm3",
        ALL,
        1,
        7,
    ),
    (
        "vpsrlq $54,%xmm1,%xmm1; vpsrlvq %xmm1,%xmm2,%xmm3",
        ALL,
        1,
        7,
    ),
    (
        "vpsrld $22,%ymm1,%ymm1; vpsravd %ymm1,%ymm2,%ymm3; vextractf128 $1,%ymm3,0x90(%rdi)",
        ALL,
        1,
        15,
    ),
    ("movbe 0x18(%rbx),%rax", ALL, 0, 0),
    ("movbe %cx,0x20(%rbx)", ALL, 0, 0),
    ("std; popcnt 0x18(%rbx),%r9w", ALL | fl::DF, 1, 1),
    ("std; ptest %xmm1,%xmm2", ALL | fl::DF, 1, 2),
    (
        "vmovups 0x40(%rbx),%ymm1; vmovups 0x60(%rbx),%ymm2; vptest %ymm1,%ymm2",
        ALL,
        2,
        14,
    ),
    (
        "vmovups 0x40(%rbx),%ymm1; vandps %ymm1,%ymm2,%ymm2; vptest %ymm1,%ymm2",
        ALL,
        2,
        15,
    ),
    // (the low lanes' AND zero: ZF from the upper lanes alone)
    (
        "vmovups 0x40(%rbx),%ymm1; vperm2f128 $0x08,%ymm1,%ymm1,%ymm2; vptest %ymm2,%ymm1",
        ALL,
        2,
        16,
    ),
    // emu-7 (x86-emulator.md 10.37)
    ("std; vtestps %xmm1,%xmm2", ALL | fl::DF, 1, 2),
    (
        "vmovups 0x40(%rbx),%ymm1; vmovups 0x60(%rbx),%ymm2; vtestpd %ymm1,%ymm2",
        ALL,
        2,
        6,
    ),
    (
        "vmovups 0x60(%rbx),%ymm2; vtestps 0x40(%rbx),%ymm2",
        ALL,
        1,
        6,
    ),
    ("std; lzcnt %rcx,%rax", ALL | fl::DF, 1, 10),
    ("lzcnt 0x18(%rbx),%r9d; setc %r8b; setz %r10b", ALL, 0, 8),
    ("rorx $13,%rcx,%rax", ALL, 0, 0),
    ("rorx $7,0x18(%rbx),%r11d", ALL, 0, 0),
    // (YMM2/3 loaded first: the upper half's zeroing stores must show)
    (
        "vmovups 0x40(%rbx),%ymm2; vpinsrw $3,%ecx,%xmm1,%xmm2; vextractf128 $1,%ymm2,0x90(%rdi)",
        ALL,
        1,
        2,
    ),
    (
        "vmovups 0x40(%rbx),%ymm3; vpinsrw $5,0x18(%rbx),%xmm3,%xmm3; \
         vextractf128 $1,%ymm3,0x90(%rdi)",
        ALL,
        1,
        2,
    ),
    (
        "vmovups 0x40(%rbx),%ymm1; vpermilpd $0x9,%ymm1,%ymm2; vextractf128 $1,%ymm2,0x90(%rdi)",
        ALL,
        1,
        4,
    ),
    (
        "vmovups 0x40(%rbx),%ymm1; vmovups 0x60(%rbx),%ymm3; vpermilpd %ymm3,%ymm1,%ymm2; \
         vextractf128 $1,%ymm2,0x90(%rdi)",
        ALL,
        2,
        4,
    ),
    (
        "vmovups 0x60(%rbx),%ymm2; vpermilpd 0x40(%rbx),%xmm1,%xmm2; \
         vextractf128 $1,%ymm2,0x90(%rdi)",
        ALL,
        1,
        3,
    ),
    // emu-7 (x86-emulator.md 10.37)
    ("vmovups 0x40(%rbx),%ymm1; vmovmskps %ymm1,%eax", ALL, 1, 0),
    ("vmovups 0x40(%rbx),%ymm2; vmovmskpd %ymm2,%r9d", ALL, 1, 0),
    // (most survivors: the special-operand selects, which random states seldom reach;
    // tests/approx.rs checks them by construction; x86-emulator.md 10.42: special lanes masked to
    // 1.0 before the arithmetic, results by integer masks, the FPSR restore skipped when IXC was
    // set. Since the wow-text2 review the states give these forms special lanes and flags/RC, 23/18/53 -> 10/5/32)
    // (the operands are special lanes from 0x3a0(%rdi), MXCSR from 0x394(%rdi): flags clear,
    // PE set, others set, so both sides of the FPSR restore run)
    (
        "ldmxcsr 0x394(%rdi); movups 0x3a0(%rdi),%xmm1; rcpps %xmm1,%xmm2",
        ALL,
        2,
        10,
    ),
    (
        "ldmxcsr 0x394(%rdi); movups 0x3a0(%rdi),%xmm3; rsqrtps %xmm3,%xmm3",
        ALL,
        2,
        5,
    ),
    (
        "ldmxcsr 0x394(%rdi); vmovups 0x3a0(%rdi),%xmm1; vinsertf128 $1,0x40(%rbx),%ymm1,%ymm1; \
         vrcpps %ymm1,%ymm2; vextractf128 $1,%ymm2,0x90(%rdi)",
        ALL,
        3,
        32,
    ),
    // emu-7: F16C, VCVTTPS2DQ, VHADDPS (x86-emulator.md 10.37).
    // Survivors: the stores zeroing an upper half (already zero in the states), VCVTPS2PH $4's
    // MXCSR.RC check (the states round to nearest; game_forms covers every RC) and VHADDPS's
    // NaN escape (game_forms' edge operands reach it)
    ("vcvtph2ps %xmm1,%xmm2", ALL, 0, 6),
    (
        "vcvtph2ps 0x40(%rbx),%ymm2; vextractf128 $1,%ymm2,0x90(%rdi)",
        ALL,
        0,
        3,
    ),
    ("vcvtps2ph $4,%xmm1,%xmm2", ALL, 0, 16),
    (
        // (12 survivors in the directed-RC exit to the interpreter, which these states, all
        // at RC nearest, never take; tests/mxcsr_ctl.rs runs it under every RC)
        "vmovups 0x40(%rbx),%ymm1; vcvtps2ph $0,%ymm1,0x90(%rdi)",
        ALL,
        1,
        12,
    ),
    ("vcvttps2dq %xmm1,%xmm2", ALL, 0, 6),
    ("vhaddps %xmm1,%xmm3,%xmm2", ALL, 0, 9),
    (
        "vmovups 0x40(%rbx),%ymm1; vhaddps 0x60(%rbx),%ymm1,%ymm2; vextractf128 $1,%ymm2,0x90(%rdi)",
        ALL,
        1,
        12,
    ),
    // MXCSR's controls (`ldmxcsr 0x398(%rdi)`: none or FTZ|DAZ, under each RC; not FTZ or DAZ
    // alone, which leave generated code: a form must stay one translation): LDMXCSR's FPCR stub
    // call, a flush, STMXCSR's PE for it (DE masked: the JIT tracks it only with exact_de).
    // Survivors: LDMXCSR's flag copy into FPSR (these MXCSRs load no flags) and DAZ-alone exit
    // (never taken here); STMXCSR's PE for a flush the random operands rarely produce
    (
        "ldmxcsr 0x398(%rdi); mulps %xmm1,%xmm0; stmxcsr 0x20(%rdi); andl $-3,0x20(%rdi)",
        ALL,
        2,
        10,
    ),
    (
        "ldmxcsr 0x398(%rdi); mulps %xmm1,%xmm0; stmxcsr 0x20(%rdi); andl $-3,0x20(%rdi)",
        ALL,
        0,
        // (27 under Config::fp_exceptions, the default: LDMXCSR's unmasked-class check)
        27,
    ),
    // AES-NI, VAES and PCLMULQDQ in the JIT (AESE/AESD/AESMC/AESIMC, TBL, PMULL; x86-avx M1).
    // Survivors: the MOVI that zeroes AESE/AESD's first operand (the scratch register is
    // already zero in these states), the m128 alignment check (no state misaligns RBX), EXT's
    // half the selected PMULL never reads, and VEX.128's upper-half clears (not compared here)
    ("aesenc %xmm1,%xmm0", ALL, 0, 2),
    ("aesenclast 0x60(%rbx),%xmm2", ALL, 0, 3),
    ("aesdec %xmm3,%xmm4", ALL, 0, 2),
    ("aesdeclast %xmm5,%xmm6", ALL, 0, 2),
    ("aesimc 0x60(%rbx),%xmm7", ALL, 0, 2),
    ("aeskeygenassist $0x1b,%xmm1,%xmm2", ALL, 0, 3),
    ("pclmulqdq $0x01,%xmm1,%xmm0", ALL, 0, 1),
    ("pclmulqdq $0x11,0x60(%rbx),%xmm3", ALL, 0, 2),
    ("vaesenc %xmm1,%xmm2,%xmm3", ALL, 0, 9),
    // Appended (a form's states follow its index): locked operands inside one
    // 16-byte granule but misaligned (one LSE2 atomic, inline) and across a granule (the
    // split-lock helper) reach both sides of the granule check the aligned forms cannot; LOCK
    // BTS/BTR/BTC: one LSE atomic on the whole element
    // (across a granule the inline LSE words never run: they survive, the check's do not)
    ("xadd %rdx,0x44(%rbx)", ALL, 0, 8),
    ("xadd %rdx,0x4c(%rbx)", ALL, 0, 25),
    ("cmpxchg %rcx,0x4a(%rbx)", ALL, 0, 27),
    ("cmpxchg %rcx,0x4e(%rbx)", ALL, 0, 27),
    ("lock cmpxchg %ecx,0x4b(%rbx)", ALL, 0, 14),
    ("lock cmpxchg %ecx,0x4e(%rbx)", ALL, 0, 32),
    ("lock btsl $13,0x44(%rbx)", C, 0, 22),
    ("lock btrq $45,0x40(%rbx)", C, 0, 22),
    ("lock btcl $3,0x4e(%rbx)", C, 0, 31),
    ("cmpxchg %rcx,0x44(%rbx)", ALL, 0, 10),
    // Config::int_fast (cfg_of): DIV/IDIV r/m32 and r/m64, the common case inline,
    // the wide path, #DE and the helper out of line at the block's end. XOR EDX,EDX's and
    // CDQ/CQO's dividends never take the wide path (its words survive there); the forms with
    // EDX/RDX below the divisor take it every time (the common case's words and the helper call
    // survive there)
    ("xor %edx,%edx; divl %ecx", 0, 1, 23),
    ("mov %ebx,%eax; cltd; idivl %ecx", 0, 2, 39),
    ("cqto; idivq %rcx", 0, 1, 16),
    (
        "or $1,%ecx; mov %ecx,%edx; shr $1,%edx; divl %ecx",
        0,
        3,
        14,
    ),
    ("mov %ecx,%edx; sar $3,%edx; idivl %ecx", 0, 2, 26),
    (
        "or $1,%rcx; mov %rcx,%rdx; shr $1,%rdx; divq 0x10(%rbx)",
        0,
        3,
        21,
    ),
    // ZEROIDIOM (Config::zero_idiom, cfg_of): XOR/SUB of a register with itself at
    // every width with its flags dead (the CMP after it), one with them live, PXOR x,x
    ("xor %al,%al; cmp %r8,%r9", ALL, 0, 0),
    ("sub %ah,%ah; cmp %r8,%r9", ALL, 0, 0),
    ("xor %r9w,%r9w; cmp %r8,%r10", ALL, 0, 0),
    ("sub %edx,%edx", ALL, 0, 6),
    ("xor %r12,%r12; cmp %r8,%r9", ALL, 0, 0),
    ("pxor %xmm3,%xmm3", 0, 0, 0),
    // OPT-XLATE partial_reg_8_16 (Config::narrow_fast, cfg_of): 8/16-bit register and
    // AH..BH forms with their flags dead (the CMP after), and MOV/MOVSX/NOT, which write none
    // (a written or read high byte other than BH where it matters: RBX is the data area's
    // address, BH 0 in every state)
    ("or $5,%al; cmp %r8,%r9", ALL, 0, 0),
    ("and $0xf0,%ah; cmp %r8,%r9", ALL, 0, 0),
    ("xor $0x1234,%cx; cmp %r8,%r9", ALL, 0, 0),
    ("add $3,%bh; cmp %r8,%r9", ALL, 0, 0),
    ("add $0xff,%ch; cmp %r8,%r9", ALL, 0, 0),
    ("add %ah,%al; cmp %r8,%r9", ALL, 0, 0),
    ("sub %dh,%cl; cmp %r8,%r9", ALL, 0, 0),
    ("and %al,%dh; cmp %r8,%r9", ALL, 0, 0),
    ("or %dh,%ch; cmp %r8,%r9", ALL, 0, 0),
    ("add %ah,%ah; cmp %r8,%r9", ALL, 0, 0),
    ("incb %al; cmp %r8,%r9", ALL, 0, 0),
    ("decb %bh; cmp %r8,%r9", ALL, 0, 0),
    ("negw %dx; cmp %r8,%r9", ALL, 0, 0),
    ("notb %ah", ALL, 0, 0),
    ("mov %ah,%cl", ALL, 0, 0),
    ("movb $0,%dh", ALL, 0, 0),
    ("movsbw %ah,%dx", ALL, 0, 0),
    // (CMPXCHG16B under NZCV-CARRIER, ZF set in the carrier's record form; the
    // other flags live at the block's end, and read by SETcc after. 4 survivors each:
    // - word 1 (tst x12, #0xf) op 3 -> ands x30, x12, #0xf: equivalent (same NZCV, dead x30)
    // - word 2 (b.ne #GP) op 0 -> nop: coverage gap (0x40(%rbx) always aligned; cx16.rs covers #GP)
    // - word 8 (cmp x16, x8) op 3 -> subs x30, x16, x8: equivalent (same NZCV, dead x30)
    // - word 9 (ccmp x17, x1, #0, eq) op 3 -> ccmp ..., #1, eq: equivalent (rmif overwrites V))
    (
        "cmovs 0x40(%rbx),%rax; cmovc 0x48(%rbx),%rdx; lock cmpxchg16b 0x40(%rbx); setz %r11b",
        ALL,
        2,
        4,
    ),
    (
        "cmovs 0x40(%rbx),%rax; cmovc 0x48(%rbx),%rdx; cmpxchg16b 0x40(%rbx)",
        ALL,
        2,
        4,
    ),
    // (flag-transparent x87 preserves `Tr::known` across both the fast path
    // (FLDL, form 282) and helper_inst_body (FNCLEX, form 284) into ADC and carrier exit (4
    // survivors each: word 0 `cmn`->`adds x30` equivalent, plus 3× `movz FOP,#ADC64` dead at
    // carrier_known exit); FCOMI (form 283) clears `known` so SETB (nth = 4) reads FCOMI's
    // materialized flags rather than ADD's)
    (
        "add %rcx,%rax; fldl 0x10(%rbx); adc %rdx,%r8; fnsave 0x300(%rdi)",
        ALL,
        2,
        4,
    ),
    (
        "add %rcx,%rax; fldl 0x10(%rbx); fldl 0x18(%rbx); fcomi %st(1),%st; setb %dl; fnsave 0x300(%rdi)",
        ALL,
        4,
        170,
    ),
    (
        "add %rcx,%rax; fnclex; adc %rdx,%r8; fnsave 0x300(%rdi)",
        ALL,
        2,
        4,
    ),
];

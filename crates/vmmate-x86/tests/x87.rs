//! x87 conformance: snippets run natively under Rosetta 2 (the oracle) and in the emulator
//! (interpreter and JIT); results are stored to memory (FSTP m64, FNSTSW) and compared. Every
//! snippet starts with FNINIT and a control word of 0x027F (Windows' default: 53-bit
//! precision, nearest), the mode the emulator's double-precision registers model exactly.
//! Unit tests cover the 80-bit conversions and the FSAVE/FXSAVE images.

use vmmate_x86::Mode;
use vmmate_x86::jit::Config;
use vmmate_x86::state::{CpuState, fl, reg};
use vmmate_x86::testkit::{self, Case, GoldenOracle, Snap};
use vmmate_x86::x87;

/// Input table at RSI (data + 0x100). Offsets are referenced by the snippets.
fn inputs() -> Vec<u8> {
    let mut v = vec![0u8; 0x100];
    let mut put = |o: usize, b: &[u8]| v[o..o + b.len()].copy_from_slice(b);
    let f = |x: f64| x.to_le_bytes();
    put(0x00, &f(1.5));
    put(0x08, &f(-2.25));
    put(0x10, &f(3.0));
    put(0x18, &f(0.1));
    put(0x20, &f(1e300));
    put(0x28, &f(-0.0));
    put(0x30, &f(f64::INFINITY));
    put(0x38, &0x7ff8_0000_0000_1234u64.to_le_bytes()); // QNaN
    put(0x40, &f(2.5));
    put(0x48, &f(-3.5));
    put(0x50, &f(1e-310)); // double subnormal
    put(0x58, &f(7.0));
    put(0x60, &1.25f32.to_le_bytes());
    put(0x64, &(-0.1f32).to_le_bytes());
    put(0x68, &123_456i32.to_le_bytes());
    put(0x6c, &(-7i32).to_le_bytes());
    put(0x70, &(-300i16).to_le_bytes());
    put(0x72, &77i16.to_le_bytes());
    put(0x74, &0x0001_0001u32.to_le_bytes()); // f32 subnormal
    put(0x78, &0x0012_3456_789a_bcdei64.to_le_bytes()); // exact in a double
    // 80-bit pi (full 64-bit significand), then 1 + 2^-60 (rounds to 1.0 in double).
    put(0x80, &0xc90f_daa2_2168_c235u64.to_le_bytes());
    put(0x88, &0x4000u16.to_le_bytes());
    put(0x8a, &0x8000_0000_0000_0010u64.to_le_bytes());
    put(0x92, &0x3fffu16.to_le_bytes());
    put(0x98, &f(1e10));
    put(0xa0, &f(123_456.789));
    put(0xa8, &f(0.5));
    put(0xb0, &f(1e20));
    put(0xb8, &0x7ff0_0000_0000_0001u64.to_le_bytes()); // SNaN
    put(0xc0, &f(-1e-5));
    put(0xc8, &f(1.180_591_620_717_411_3e21)); // 2^70
    put(0xd0, &f(1e-300));
    put(0xd8, &f(100.0));
    // Packed BCD -1234567890123
    put(
        0xe0,
        &[0x23, 0x01, 0x89, 0x67, 0x45, 0x23, 0x01, 0, 0, 0x80],
    );
    put(0xea, &f(-1.5));
    put(0xf2, &f(0.75));
    put(0xfa, &0x7fffu16.to_le_bytes());
    v
}

/// Second input table at RSI + 0x100: 80-bit special encodings (10-byte stride).
fn inputs80() -> Vec<u8> {
    let enc: [(u64, u16); 10] = [
        (0x8000_0000_0000_0400, 0x3fff), // 1 + 2^-53: tie, rounds to even (1.0)
        (0x8000_0000_0000_0c00, 0x3fff), // 1 + 3*2^-53: tie, rounds up
        (0xffff_ffff_ffff_ffff, 0x43fe), // overflows double -> inf
        (0x8000_0000_0000_0000, 0x3c00), // 2^-1023: double subnormal
        (0xc000_0000_0000_0000, 0x3bcc), // tiny: rounds to zero or min subnormal
        (0x8000_0000_0000_0000, 0x7fff), // +inf
        (0xc000_0000_0000_0000, 0xffff), // indefinite
        (0x0000_0000_0000_0001, 0x0000), // 80-bit denormal -> 0
        (0x8000_0000_0000_0000, 0x8000 | 0x4001), // -4.0
        (0xffff_ffff_ffff_f800, 0x3ffe), // 1 - 2^-53 exactly representable? (rounds)
    ];
    let mut v = vec![0u8; 0x100];
    for (k, (m, e)) in enc.iter().enumerate() {
        v[10 * k..10 * k + 8].copy_from_slice(&m.to_le_bytes());
        v[10 * k + 8..10 * k + 10].copy_from_slice(&e.to_le_bytes());
    }
    v
}

const PROLOGUE: &str = "fninit; movw $0x27f,(%rbx); fldcw (%rbx)";

/// (name, AT&T body, f64 output slots (at RDI) compared within 1 ulp instead of exactly).
const SNIPPETS: &[(&str, &str, &[usize])] = &[
    (
        "load_store",
        "fldl (%rsi); flds 0x60(%rsi); fldt 0x80(%rsi); fld %st(1); fstpl (%rdi); fstpl 8(%rdi); \
         fsts 16(%rdi); fstpt 24(%rdi); fldl 8(%rsi); fstl 40(%rdi); fstps 48(%rdi); fnstsw %ax",
        &[],
    ),
    (
        // Copy routines move 8 bytes with FILD/FISTP m64 and 80-bit variables with
        // FLD/FSTP m80: both must be exact for every bit pattern (double registers round)
        "move_exact",
        "fildll (%rsi); fistpll (%rdi); fildll 8(%rsi); fistpll 8(%rdi); fildll 0x18(%rsi); \
         fildll 0x20(%rsi); fxch %st(1); fistpll 16(%rdi); fistpll 24(%rdi); \
         fldt 0x100(%rsi); fstpt 32(%rdi); fldt 0x10a(%rsi); fstpt 48(%rdi); \
         fldt 0x136(%rsi); fstpt 64(%rdi); fnstsw %ax",
        &[],
    ),
    (
        // i64::MAX rounds to 2^63 as a double (FISTP would store the indefinite integer);
        // an installer's SHA-1 of a DLL holding FF*7 7F failed with this
        "move_exact_extremes",
        "movabsq $0x7fffffffffffffff,%rax; movq %rax,0x80(%rdi); fildll 0x80(%rdi); fistpll (%rdi); \
         movabsq $0x8000000000000000,%rax; movq %rax,0x88(%rdi); fildll 0x88(%rdi); fistpll 8(%rdi); \
         movabsq $0x7ffffffffffffe01,%rax; movq %rax,0x90(%rdi); fildll 0x90(%rdi); fistpll 16(%rdi); \
         fnstsw %ax",
        &[],
    ),
    (
        // IE/ZE/OE unmasked (as some runtimes set them; 53-bit precision here): the JIT's fast paths
        // still apply, only PE may be raised and it is masked
        "unmasked_ie_ze_oe",
        "movw $0x0232,2(%rbx); fldcw 2(%rbx); fldl (%rsi); faddl 8(%rsi); fmull 0x18(%rsi); \
         fdivl 0x10(%rsi); fstl (%rdi); fldl 8(%rsi); fsubp; fstpl 8(%rdi); fildll 0x78(%rsi); \
         fistpll 16(%rdi); fildll 0x18(%rsi); fistpll 24(%rdi); fnstsw %ax; fnclex",
        &[],
    ),
    (
        "load_store_int",
        "filds 0x70(%rsi); fildl 0x68(%rsi); fildll 0x78(%rsi); fistpll (%rdi); fistpl 8(%rdi); \
         fistps 12(%rdi); filds 0x72(%rsi); fists 14(%rdi); fistl 16(%rdi); fstpl 24(%rdi); fnstsw %ax",
        &[],
    ),
    (
        "constants",
        "fld1; fldl2t; fldl2e; fldpi; fldlg2; fldln2; fldz; fstpl (%rdi); fstpl 8(%rdi); fstpl 16(%rdi); \
         fstpl 24(%rdi); fstpl 32(%rdi); fstpl 40(%rdi); fstpl 48(%rdi); fnstsw %ax",
        &[],
    ),
    (
        "arith_mem64",
        "fldl (%rsi); faddl 8(%rsi); fstl (%rdi); fmull 0x18(%rsi); fstl 8(%rdi); fsubl 0x18(%rsi); fstl 16(%rdi); \
         fsubrl 0x58(%rsi); fstl 24(%rdi); fdivl 0x10(%rsi); fstl 32(%rdi); fdivrl 0x40(%rsi); fstpl 40(%rdi); fnstsw %ax",
        &[],
    ),
    (
        "arith_mem32",
        "flds 0x60(%rsi); fadds 0x64(%rsi); fstl (%rdi); fmuls 0x64(%rsi); fstl 8(%rdi); fsubs 0x60(%rsi); fstl 16(%rdi); \
         fsubrs 0x64(%rsi); fstl 24(%rdi); fdivs 0x64(%rsi); fstl 32(%rdi); fdivrs 0x60(%rsi); fstpl 40(%rdi); fnstsw %ax",
        &[],
    ),
    (
        "arith_int",
        "fldl 0x18(%rsi); fiaddl 0x68(%rsi); fstl (%rdi); fimuls 0x70(%rsi); fstl 8(%rdi); fisubl 0x6c(%rsi); \
         fstl 16(%rdi); fisubrs 0x72(%rsi); fstl 24(%rdi); fidivl 0x68(%rsi); fstl 32(%rdi); fidivrs 0x70(%rsi); \
         fstl 40(%rdi); ficoml 0x6c(%rsi); fnstsw 48(%rdi); ficomps 0x72(%rsi); fnstsw %ax",
        &[],
    ),
    (
        "arith_reg",
        "fldl 0x10(%rsi); fldl 0x18(%rsi); fldl (%rsi); fadd %st(1),%st; fmul %st(2),%st; fsub %st(1),%st; \
         fsubr %st(2),%st; fdiv %st(1),%st; fdivr %st(2),%st; fstl (%rdi); fadd %st,%st(1); fmul %st,%st(2); \
         fsub %st,%st(1); fsubr %st,%st(2); fdiv %st,%st(1); fdivr %st,%st(2); fstpl 8(%rdi); fstpl 16(%rdi); \
         fstpl 24(%rdi); fnstsw %ax",
        &[],
    ),
    (
        "arith_pop",
        "fldl 0x10(%rsi); fldl 0x18(%rsi); fldl (%rsi); fldl 8(%rsi); fldl 0x40(%rsi); fldl 0x58(%rsi); fldl 0xd8(%rsi); \
         faddp %st,%st(2); fsubp %st,%st(1); fsubrp %st,%st(2); fmulp %st,%st(1); fdivp %st,%st(2); fdivrp %st,%st(1); \
         fstpl (%rdi); fnstsw %ax",
        &[],
    ),
    (
        "arith_special",
        "fld1; fldz; fdivrp; fstpl (%rdi); fnstsw 8(%rdi); fnclex; fldz; fldz; fdivrp; fstpl 16(%rdi); fnstsw 24(%rdi); \
         fnclex; fldl 0x30(%rsi); fsubl 0x30(%rsi); fstpl 32(%rdi); fnstsw 40(%rdi); fnclex; fldl 0x38(%rsi); \
         faddl (%rsi); fstpl 48(%rdi); fnstsw 56(%rdi); fnclex; fldl 0x20(%rsi); fmull 0x20(%rsi); fstpl 64(%rdi); \
         fnstsw 72(%rdi); andw $0xfdff,72(%rdi); fnclex; fldl 0x30(%rsi); fchs; fmull 0x28(%rsi); fstpl 80(%rdi); fnstsw %ax",
        &[],
    ),
    (
        "inexact_c1",
        "fld1; fdivl 0x10(%rsi); fnstsw (%rdi); fstpl 8(%rdi); fnclex; fldl 0x58(%rsi); fdivl 0x10(%rsi); fnstsw 16(%rdi); \
         fstpl 24(%rdi); fnclex; fldl 0x18(%rsi); faddl 0x10(%rsi); fnstsw 32(%rdi); fstpl 40(%rdi); fnclex; \
         fldl 0x18(%rsi); fmull 0x18(%rsi); fnstsw 48(%rdi); fstpl 56(%rdi); fnclex; fldl 0x10(%rsi); fsqrt; \
         fnstsw 64(%rdi); fstpl 72(%rdi); fnclex; fldl 0x18(%rsi); fchs; fdivl 0x10(%rsi); fnstsw %ax; fstpl 80(%rdi)",
        &[],
    ),
    (
        "compare",
        "fldl (%rsi); fcoml 8(%rsi); fnstsw (%rdi); fcoml (%rsi); fnstsw 2(%rdi); fcoml 0x10(%rsi); fnstsw 4(%rdi); \
         fldl 0x38(%rsi); fucomp %st(1); fnstsw 6(%rdi); fldl 0x10(%rsi); fcom %st(1); fnstsw 8(%rdi); fucom %st(1); fnstsw 10(%rdi); \
         ftst; fnstsw 12(%rdi); fcomp %st(1); fnstsw 14(%rdi); fldl 0x28(%rsi); ftst; fnstsw 16(%rdi); fucomp; \
         fnstsw 18(%rdi); fldl 8(%rsi); fcomps 0x60(%rsi); fnstsw 20(%rdi); fldl 8(%rsi); fldl (%rsi); fcompp; \
         fnstsw 22(%rdi); fldl 0x38(%rsi); fcoml (%rsi); fnstsw 24(%rdi); fldl (%rsi); fucompp; fnstsw %ax",
        &[],
    ),
    (
        "fcomi",
        "fldl (%rsi); fldl 8(%rsi); fcomi %st(1),%st; setb %al; sete %cl; setp %dl; seto %r8b; fucomi %st(1),%st; \
         seta %r9b; fxch; fcomi %st(1),%st; setb %r10b; fld %st(0); fucomip %st(1),%st; sete %r11b; setp %r12b; \
         fldl 0x38(%rsi); fucomip %st(1),%st; setp %r13b; setb %r14b; sete %r15b; fnstsw (%rdi); fldl 0x38(%rsi); \
         fcomip %st(1),%st; fnstsw 2(%rdi)",
        &[],
    ),
    (
        "fxam",
        "fxam; fnstsw (%rdi); fldz; fxam; fnstsw 2(%rdi); fchs; fxam; fnstsw 4(%rdi); fldl (%rsi); fxam; fnstsw 6(%rdi); \
         fldl 8(%rsi); fxam; fnstsw 8(%rdi); fldl 0x30(%rsi); fxam; fnstsw 10(%rdi); fchs; fxam; fnstsw 12(%rdi); \
         fldl 0x38(%rsi); fxam; fnstsw 14(%rdi); fldl 0x50(%rsi); fxam; fnstsw 16(%rdi); ffree %st(0); fxam; \
         fnstsw 18(%rdi); andw $0x4500,(%rdi); andw $0x4700,2(%rdi); andw $0x4700,4(%rdi); andw $0x4700,6(%rdi); \
         andw $0x4700,8(%rdi); andw $0x4700,10(%rdi); andw $0x4700,12(%rdi); andw $0x4700,14(%rdi); \
         andw $0x4700,16(%rdi); andw $0x4500,18(%rdi)",
        &[],
    ),
    (
        "fist_rounding",
        "movw $0x027f,2(%rbx); movw $0x067f,4(%rbx); movw $0x0a7f,6(%rbx); movw $0x0e7f,8(%rbx); \
         fldcw 2(%rbx); call 1f; fldcw 4(%rbx); add $64,%rdi; call 1f; fldcw 6(%rbx); add $64,%rdi; call 1f; \
         fldcw 8(%rbx); add $64,%rdi; call 1f; jmp 2f; \
         1: fldl 0x40(%rsi); fistl (%rdi); fistps 4(%rdi); fldl 0x48(%rsi); fistl 8(%rdi); fldl 0xea(%rsi); fistpll 16(%rdi); \
         fistpl 24(%rdi); fldl 0xa0(%rsi); fistl 28(%rdi); frndint; fstpl 32(%rdi); fldl 0xb0(%rsi); fistl 40(%rdi); \
         fists 44(%rdi); fistpll 48(%rdi); fldl 0x38(%rsi); fistpl 56(%rdi); fnstsw 60(%rdi); fnclex; ret; 2: cmp %rsi,%rdi",
        &[],
    ),
    (
        "fisttp",
        "fldl 0x48(%rsi); fisttpl (%rdi); fldl 0xea(%rsi); fisttps 4(%rdi); fldl 0xa0(%rsi); fisttpll 8(%rdi); \
         fldl 0xb0(%rsi); fisttpl 16(%rdi); fldl 0xb0(%rsi); fisttpll 24(%rdi); fnstsw %ax",
        &[],
    ),
    (
        "frndint_rounding",
        "fldl 0x40(%rsi); frndint; fstpl (%rdi); fldl 0x48(%rsi); frndint; fstpl 8(%rdi); fnstsw 16(%rdi); \
         movw $0x067f,2(%rbx); fldcw 2(%rbx); fldl 0xea(%rsi); frndint; fstpl 24(%rdi); movw $0x0a7f,2(%rbx); \
         fldcw 2(%rbx); fldl 0xea(%rsi); frndint; fstpl 32(%rdi); movw $0x0e7f,2(%rbx); fldcw 2(%rbx); \
         fldl 0xea(%rsi); frndint; fstpl 40(%rdi); fldl (%rsi); frndint; fstpl 48(%rdi); fnstsw %ax",
        &[],
    ),
    (
        "store_m32_rounding",
        "fldl 0x18(%rsi); fsts (%rdi); fldl 0x20(%rsi); fsts 4(%rdi); fnstsw 8(%rdi); fnclex; \
         movw $0x067f,2(%rbx); fldcw 2(%rbx); fld %st(1); fsts 12(%rdi); fchs; fstps 16(%rdi); \
         movw $0x0a7f,2(%rbx); fldcw 2(%rbx); fld %st(1); fsts 20(%rdi); fchs; fstps 24(%rdi); \
         movw $0x0e7f,2(%rbx); fldcw 2(%rbx); fld %st(1); fsts 28(%rdi); fchs; fstps 32(%rdi); fsts 36(%rdi); \
         fnstsw %ax",
        &[],
    ),
    (
        "fprem",
        "fldl 0x10(%rsi); fldl 0xd8(%rsi); fprem; fnstsw (%rdi); fstl 8(%rdi); fldl 0xd8(%rsi); fprem1; fnstsw 16(%rdi); \
         fstpl 24(%rdi); fstp %st(0); fldl 0x48(%rsi); fldl 0x58(%rsi); fchs; fprem; fnstsw 32(%rdi); fstl 40(%rdi); \
         fldl 0x58(%rsi); fprem1; fnstsw 48(%rdi); fstpl 56(%rdi); fstp %st(0); fldl 0x40(%rsi); fldl 0x58(%rsi); \
         fprem1; fnstsw 64(%rdi); fstpl 72(%rdi); fstp %st(0); fldl 0x18(%rsi); fldl 0x10(%rsi); fprem1; fstpl 80(%rdi); \
         fnstsw %ax",
        &[],
    ),
    (
        "fprem_partial",
        "fldl 0xd0(%rsi); fldl 0x20(%rsi); fprem; fnstsw (%rdi); fstl 8(%rdi); fprem; fnstsw 16(%rdi); fstl 24(%rdi); \
         1: fprem; fnstsw %ax; test $0x400,%ax; jnz 1b; fstpl 32(%rdi); fldl 0x18(%rsi); fldl 0xc8(%rsi); fprem1; \
         fnstsw 40(%rdi); fstl 48(%rdi); 2: fprem1; fnstsw %ax; test $0x400,%ax; jnz 2b; fstpl 56(%rdi)",
        &[],
    ),
    (
        "fscale_fxtract",
        "fldl 0x10(%rsi); fldl (%rsi); fscale; fstpl (%rdi); fstp %st(0); fldl 0x48(%rsi); fldl 0x58(%rsi); fscale; \
         fstpl 8(%rdi); fstp %st(0); fldl 0x58(%rsi); fxtract; fstpl 16(%rdi); fstpl 24(%rdi); fldl 0x50(%rsi); \
         fxtract; fstpl 32(%rdi); fstpl 40(%rdi); fldl 0x08(%rsi); fxtract; fstpl 48(%rdi); fstpl 56(%rdi); \
         fnstsw 64(%rdi); fldz; fxtract; fstpl 72(%rdi); fstpl 80(%rdi); fnstsw %ax",
        &[],
    ),
    (
        "unary",
        "fldl 8(%rsi); fabs; fstl (%rdi); fchs; fstl 8(%rdi); fsqrt; fstpl 16(%rdi); fldl 8(%rsi); fsqrt; fstpl 24(%rdi); \
         fnstsw 32(%rdi); fnclex; fldl 0x28(%rsi); fsqrt; fstpl 40(%rdi); fldl 0x38(%rsi); fchs; fstpl 48(%rdi); \
         fnop; fnstsw %ax",
        &[],
    ),
    (
        "stack_wrap",
        "fld1; fldl (%rsi); fldl 8(%rsi); fldl 0x10(%rsi); fldl 0x18(%rsi); fldl 0x40(%rsi); fldl 0x48(%rsi); \
         fldl 0x58(%rsi); fnstsw (%rdi); fldl 0xd8(%rsi); fnstsw 2(%rdi); fstl 8(%rdi); fnclex; fincstp; fincstp; \
         fstl 16(%rdi); fdecstp; fstl 24(%rdi); fxch %st(3); fstl 32(%rdi); fstp %st(2); fstl 40(%rdi); \
         ffree %st(1); fnstenv 48(%rdi); movl $0,60(%rdi); movl $0,64(%rdi); movl $0,68(%rdi); movl $0,72(%rdi); \
         fldcw (%rbx); fnstsw %ax",
        &[],
    ),
    (
        "underflow",
        "fadd %st(1),%st; fnstsw (%rdi); fstpl 8(%rdi); fnstsw 16(%rdi); fnclex; fldl (%rsi); fxch %st(2); \
         fnstsw 18(%rdi); fstpl 24(%rdi); fstpl 32(%rdi); fstpl 40(%rdi); fnstsw 48(%rdi); fnclex; fld %st(5); \
         fstpl 56(%rdi); fnstsw 64(%rdi); fnclex; fistl 72(%rdi); fnstsw %ax",
        &[],
    ),
    (
        "fcmov",
        "fldl (%rsi); fldl 8(%rsi); fldl 0x10(%rsi); fldl 0x18(%rsi); mov $1,%eax; cmp $2,%eax; \
         fcmovb %st(1),%st; fstl (%rdi); fcmovnb %st(2),%st; fstl 8(%rdi); fcmove %st(3),%st; fstl 16(%rdi); \
         fcmovne %st(3),%st; fstl 24(%rdi); fcmovbe %st(2),%st; fstl 32(%rdi); fcmovnbe %st(1),%st; fstl 40(%rdi); \
         fcmovu %st(3),%st; fstl 48(%rdi); fcmovnu %st(2),%st; fstl 56(%rdi); cmp %eax,%eax; fcmove %st(1),%st; \
         fstl 64(%rdi); fldl 0x38(%rsi); fucomi %st(0),%st; fstp %st(0); fcmovu %st(3),%st; fstl 72(%rdi); fnstsw %ax",
        &[],
    ),
    (
        "fsave_frstor",
        "fldl (%rsi); fldl 8(%rsi); fldz; fldl 0x30(%rsi); fnstsw 0(%rdi); fnsave 8(%rdi); movl $0,20(%rdi); \
         movl $0,24(%rdi); movl $0,28(%rdi); movl $0,32(%rdi); movq $0,76(%rdi); movq $0,84(%rdi); \
         movq $0,92(%rdi); movq $0,100(%rdi); movq $0,108(%rdi); fnstsw 120(%rdi); fnstcw 122(%rdi); fld1; frstor 8(%rdi); \
         fstpl 128(%rdi); fstpl 136(%rdi); fstpl 144(%rdi); fstpl 152(%rdi); fnstsw %ax",
        &[],
    ),
    (
        "fldenv",
        "fldl (%rsi); fldl 8(%rsi); fnstenv (%rdi); movw $0x0c7f,(%rdi); movw $0x3800,4(%rdi); movw $0xfff3,8(%rdi); \
         fldenv (%rdi); fnstcw 32(%rdi); fnstsw 34(%rdi); fxam; fnstsw 36(%rdi); fldl 0x40(%rsi); frndint; \
         fstpl 40(%rdi); fldcw (%rbx); fnstsw %ax",
        &[],
    ),
    (
        "bcd",
        "fbld 0xe0(%rsi); fstl (%rdi); fbstp 8(%rdi); fldl 0xa0(%rsi); fchs; fbstp 24(%rdi); fldl 0xb0(%rsi); \
         fbstp 40(%rdi); fnstsw %ax",
        &[],
    ),
    (
        "m80",
        "fldt 0x100(%rsi); fstpl (%rdi); fldt 0x10a(%rsi); fstpl 8(%rdi); fldt 0x114(%rsi); fstpl 16(%rdi); \
         fldt 0x11e(%rsi); fstpl 24(%rdi); fldt 0x128(%rsi); fstpl 32(%rdi); fldt 0x132(%rsi); fstpl 40(%rdi); \
         fldt 0x13c(%rsi); fstpl 48(%rdi); fldt 0x150(%rsi); fstpl 56(%rdi); fldt 0x15a(%rsi); fstpl 64(%rdi); \
         fldl 0x50(%rsi); fstpt 72(%rdi); fldl 8(%rsi); fstpt 82(%rdi); fldl 0x30(%rsi); fstpt 92(%rdi); \
         fldl 0x38(%rsi); fstpt 102(%rdi); fldz; fchs; fstpt 112(%rdi); fldl 0xd0(%rsi); fstpt 122(%rdi)",
        &[],
    ),
    (
        "snan",
        "fldl 0xb8(%rsi); fnstsw (%rdi); fstpl 8(%rdi); fnclex; fldl (%rsi); faddl 0xb8(%rsi); fnstsw 16(%rdi); \
         fstpl 24(%rdi); fnclex; fldl 0x38(%rsi); fldl (%rsi); fchs; faddp; fstpl 32(%rdi); fnstsw %ax",
        &[],
    ),
    (
        "precision24",
        "movw $0x007f,2(%rbx); fldcw 2(%rbx); fld1; fdivl 0x10(%rsi); fstpl (%rdi); fldl 0x10(%rsi); fsqrt; fstpl 8(%rdi); \
         fldl 0x18(%rsi); faddl 0x58(%rsi); fstpl 16(%rdi); fldl 0x18(%rsi); fmull 0x18(%rsi); fstpl 24(%rdi); \
         fldl 0x20(%rsi); fmull 0x18(%rsi); fstpl 32(%rdi); fnstsw %ax",
        &[],
    ),
    (
        "transcendental",
        "fldl 0x18(%rsi); fsin; fstpl (%rdi); fldl (%rsi); fcos; fstpl 8(%rdi); fldl 8(%rsi); fsincos; fstpl 16(%rdi); \
         fstpl 24(%rdi); fldl 0xf2(%rsi); fptan; fstpl 32(%rdi); fstpl 40(%rdi); fldl (%rsi); fldl 0x10(%rsi); fpatan; \
         fstpl 48(%rdi); fldl 0xf2(%rsi); f2xm1; fstpl 56(%rdi); fldl 0xa8(%rsi); fchs; f2xm1; fstpl 64(%rdi); \
         fldl 0x10(%rsi); fldl 0x58(%rsi); fyl2x; fstpl 72(%rdi); fldl 0x10(%rsi); fldl 0xf2(%rsi); fyl2xp1; \
         fstpl 80(%rdi); fldl 0x58(%rsi); fsin; fstpl 88(%rdi); fldl 0x58(%rsi); fcos; fstpl 96(%rdi); \
         fldl 0x08(%rsi); fldl (%rsi); fpatan; fstpl 104(%rdi); fnstsw %ax; and $0xfddf,%ax",
        &[0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13],
    ),
    (
        "transcendental_special",
        "fldl 0xc8(%rsi); fld %st(0); fmul %st(0),%st; fmul %st(0),%st; fsin; fnstsw (%rdi); fstpl 8(%rdi); \
         fldz; fsin; fstpl 16(%rdi); fldl 0x30(%rsi); fcos; fstpl 24(%rdi); fnstsw 32(%rdi); fnclex; fld1; fldz; \
         fyl2x; fstpl 40(%rdi); fnstsw 48(%rdi); fnclex; fldl 0x38(%rsi); fsincos; fstpl 56(%rdi); fstpl 64(%rdi); \
         fldz; fld1; fpatan; fstpl 72(%rdi); fnstsw %ax; and $0xfddf,%ax; andw $0xfddf,(%rdi); andw $0xfddf,32(%rdi); \
         andw $0xfddf,48(%rdi)",
        &[],
    ),
];

fn modes() -> Vec<(&'static str, Mode, Config)> {
    vec![
        ("interp", Mode::Interp, Config::default()),
        ("jit", Mode::Jit, Config::default()),
        // the x87 switches (x86-emulator.md 10.43-10.44), on the Mac's gate as well
        (
            "jit+x87_carry",
            Mode::Jit,
            Config {
                x87_carry: true,
                ..Config::default()
            },
        ),
        (
            "jit+x87_carry+x87_vcache",
            Mode::Jit,
            Config {
                x87_carry: true,
                x87_vcache: true,
                ..Config::default()
            },
        ),
        (
            "jit+x87_carry+x87_screen_run",
            Mode::Jit,
            Config {
                x87_carry: true,
                x87_screen_run: true,
                ..Config::default()
            },
        ),
        (
            "jit+all four x87 switches",
            Mode::Jit,
            Config {
                x87_carry: true,
                x87_pe_sticky: true,
                x87_vcache: true,
                x87_screen_run: true,
                ..Config::default()
            },
        ),
        (
            "jit+x87_pe_sticky",
            Mode::Jit,
            Config {
                x87_pe_sticky: true,
                ..Config::default()
            },
        ),
    ]
}

fn ulps(a: u64, b: u64) -> u64 {
    let (x, y) = (f64::from_bits(a), f64::from_bits(b));
    if x.is_nan() && y.is_nan() {
        return 0;
    }
    if (a ^ b) >> 63 != 0 {
        return if x == y { 0 } else { u64::MAX };
    }
    a.abs_diff(b)
}

/// Snippets whose JIT run is skipped: the JIT's flag liveness (`jit::translate::flag_rw`)
/// does not yet know that FCMOVcc reads CF/ZF/PF, so the flags of the preceding CMP are
/// dropped as dead. Remove once `flag_rw` handles `Op::X87` (see the module doc of x87.rs).
const JIT_PENDING: &[&str] = &[];

/// Assemble `(name, body)` snippets, each prefixed with [`PROLOGUE`].
fn assemble<'a>(snips: impl Iterator<Item = (&'a str, &'a str)>) -> testkit::Object {
    let src: String = snips
        .map(|(name, body)| {
            format!(
                ".globl _{name}\n_{name}:\n{}\n",
                format!("{PROLOGUE}; {body}").replace("; ", "\n")
            )
        })
        .chain(std::iter::once(".globl _zz_end\n_zz_end:\n".to_string()))
        .collect();
    testkit::assemble(&src).expect("assemble snippets")
}

/// The data region (inputs at +0x100 and +0x200, outputs at +0x400) and the start state.
fn initial() -> (Vec<u8>, Snap) {
    let mut data = vec![0u8; 0x1000];
    data[0x100..0x200].copy_from_slice(&inputs());
    data[0x200..0x300].copy_from_slice(&inputs80());
    let w = testkit::window();
    let mut snap = Snap::default();
    snap.gpr[reg::RBX] = w.data;
    snap.gpr[reg::RSI] = w.data + 0x100;
    snap.gpr[reg::RDI] = w.data + 0x400;
    snap.gpr[reg::RBP] = w.data + 0xf00;
    snap.gpr[reg::RSP] = w.data + 0xe00;
    snap.rflags = 0x202;
    snap.mxcsr = 0x1f80;
    (data, snap)
}

#[test]
fn x87_snippets_match_rosetta() {
    let _g = testkit::lock();
    let Some(mut oracle) = GoldenOracle::start("x87_snippets") else {
        eprintln!(
            "SKIP: x86 oracle not available (needs Rosetta and the x86_64-apple-darwin target)"
        );
        return;
    };
    let obj = assemble(SNIPPETS.iter().map(|s| (s.0, s.1)));
    let (data, snap) = initial();
    let mut failures = Vec::new();
    for (name, _, approx) in SNIPPETS {
        let code = obj.func(name);
        let case = Case {
            name,
            code,
            data: &data,
            snap,
            flag_mask: fl::ARITH,
        };
        let want = match oracle.run(code, &data, &snap) {
            Ok(w) => w,
            Err(sig) => {
                failures.push(format!("{name}: faulted under Rosetta (signal {sig})\n"));
                continue;
            }
        };
        for (mname, mode, cfg) in modes() {
            if mode == Mode::Jit && JIT_PENDING.contains(name) {
                eprintln!("{name}: JIT run skipped (JIT_PENDING)");
                continue;
            }
            match testkit::run_emulated(&case, mode, cfg) {
                Ok(mut got) => {
                    for &slot in approx.iter() {
                        let o = 0x400 + 8 * slot;
                        let a = u64::from_le_bytes(want.1[o..o + 8].try_into().unwrap());
                        let b = u64::from_le_bytes(got.1[o..o + 8].try_into().unwrap());
                        if ulps(a, b) <= 1 {
                            got.1[o..o + 8].copy_from_slice(&want.1[o..o + 8]);
                        }
                    }
                    // the JIT's native x87 arithmetic sets the host FPSR, where MXCSR's flags
                    // live while generated code runs (an accepted deviation: x87 code's flags
                    // may show in MXCSR); the interpreter keeps them apart
                    if mode == Mode::Jit {
                        got.0.mxcsr = (got.0.mxcsr & !0x3f) | (want.0.mxcsr & 0x3f);
                    }
                    let d = testkit::diff(&want, &got, fl::ARITH);
                    if !d.is_empty() {
                        failures.push(format!("{name} [{mname}]:\n{d}"));
                    }
                }
                Err(f) => failures.push(format!("{name} [{mname}]: fault {f:?}")),
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{} mismatches:\n{}",
        failures.len(),
        failures.join("")
    );
}

/// Undocumented register-form aliases (Rosetta rejects them with SIGILL, so they are checked
/// against their documented equivalents in the emulator): (alias bytes, canonical form).
const ALIASES: &[(&str, &str)] = &[
    (".byte 0xdd,0xca", "fxch %st(2)"),               // FXCH4
    (".byte 0xdf,0xca", "fxch %st(2)"),               // FXCH7
    (".byte 0xdc,0xd1", "fcom %st(1)"),               // FCOM2
    (".byte 0xdc,0xd9", "fcomp %st(1)"),              // FCOMP3
    (".byte 0xde,0xd1", "fcomp %st(1)"),              // FCOMP5
    (".byte 0xd9,0xdb", "fstp %st(3)"),               // FSTP1
    (".byte 0xdf,0xd2", "fstp %st(2)"),               // FSTP8
    (".byte 0xdf,0xda", "fstp %st(2)"),               // FSTP9
    (".byte 0xdf,0xc1", "ffree %st(1); fstp %st(0)"), // FFREEP
    (".byte 0xdb,0xe0; .byte 0xdb,0xe1; .byte 0xdb,0xe4", "fnop"), // FENI/FDISI/FSETPM
];

#[test]
fn aliases_match_canonical_forms() {
    let _g = testkit::lock();
    const PRE: &str = "fldl (%rsi); fldl 8(%rsi); fldl 0x58(%rsi); fldl 0x40(%rsi)";
    const POST: &str = "fnstsw (%rdi); fnstenv 8(%rdi); fldcw (%rbx); fstpl 40(%rdi); fstpl 48(%rdi); \
                        fstpl 56(%rdi); fstpl 64(%rdi)";
    let bodies: Vec<(String, String)> = ALIASES
        .iter()
        .enumerate()
        .flat_map(|(k, (alias, canon))| {
            [
                (format!("alias{k}"), format!("{PRE}; {alias}; {POST}")),
                (format!("canon{k}"), format!("{PRE}; {canon}; {POST}")),
            ]
        })
        .collect();
    let obj = assemble(bodies.iter().map(|(n, b)| (n.as_str(), b.as_str())));
    let (data, snap) = initial();
    let run = |name: &str, mode| {
        let case = Case {
            name,
            code: obj.func(name),
            data: &data,
            snap,
            flag_mask: fl::ARITH,
        };
        testkit::run_emulated(&case, mode, Config::default())
            .unwrap_or_else(|f| panic!("{name}: fault {f:?}"))
    };
    for (k, (alias, _)) in ALIASES.iter().enumerate() {
        for (mname, mode, _) in modes() {
            let a = run(&format!("alias{k}"), mode);
            let c = run(&format!("canon{k}"), mode);
            let d = testkit::diff(&c, &a, fl::ARITH);
            assert!(d.is_empty(), "{alias} [{mname}]:\n{d}");
        }
    }
}

/// Random operand pairs at data + 0x1000 (16 bytes each), results and status words at
/// data + 0x2000 (16-byte slots); the control word comes from data + 0.
const RANDOM_ARITH: &str = "fninit; fldcw (%rbx); mov $64,%ecx; lea 0x1000(%rbx),%rsi; lea 0x2000(%rbx),%rdi; \
    1: fldl (%rsi); faddl 8(%rsi); fstpl (%rdi); fnstsw 8(%rdi); fnclex; \
    fldl (%rsi); fsubrl 8(%rsi); fstpl 16(%rdi); fnstsw 24(%rdi); fnclex; \
    fldl (%rsi); fmull 8(%rsi); fstpl 32(%rdi); fnstsw 40(%rdi); fnclex; \
    fldl (%rsi); fdivl 8(%rsi); fstpl 48(%rdi); fnstsw 56(%rdi); fnclex; \
    fldl (%rsi); fabs; fsqrt; fstpl 64(%rdi); fnstsw 72(%rdi); fnclex; \
    fldl 8(%rsi); fldl (%rsi); fcomi %st(1),%st; setb 80(%rdi); sete 81(%rdi); setp 82(%rdi); fprem; \
    fstpl 88(%rdi); fnstsw 96(%rdi); fnclex; fstp %st(0); \
    add $16,%rsi; add $112,%rdi; dec %ecx; jnz 1b; xor %eax,%eax";

const RANDOM_CONV: &str = "fninit; fldcw (%rbx); mov $64,%ecx; lea 0x1000(%rbx),%rsi; lea 0x2000(%rbx),%rdi; \
    1: fldl (%rsi); fistl (%rdi); fnstsw 4(%rdi); fnclex; fistps 6(%rdi); fnstsw 8(%rdi); fnclex; \
    fldl (%rsi); frndint; fstpl 16(%rdi); fnstsw 24(%rdi); fnclex; fldl (%rsi); fstps 26(%rdi); \
    fnstsw 30(%rdi); fnclex; fldl 8(%rsi); fistpll 32(%rdi); fnstsw 40(%rdi); fnclex; \
    add $16,%rsi; add $48,%rdi; dec %ecx; jnz 1b; xor %eax,%eax";

/// Real x87 (and Rosetta) keep the 15-bit exponent: a result beyond the double range is
/// rounded (setting C1 when it rounds up) by the FSTP m64 that follows. The emulator rounds
/// in the arithmetic instruction itself, so C1 after the store differs for those results;
/// clear it in the RANDOM_ARITH status words whose result is infinite or tiny.
fn mask_range_c1(out: &mut [u8]) {
    for i in 0..64 {
        let base = 0x2000 + 112 * i;
        for (r, s) in [(0, 8), (16, 24), (32, 40), (48, 56), (64, 72), (88, 96)] {
            let v = f64::from_le_bytes(out[base + r..base + r + 8].try_into().unwrap());
            if v.is_infinite() || v.abs() < f64::MIN_POSITIVE {
                out[base + s + 1] &= !0x02;
            }
        }
    }
}

fn random_double(rng: &mut testkit::Rng, max_exp: u64) -> f64 {
    match rng.below(20) {
        0 => 0.0,
        1 => -0.0,
        2 => f64::INFINITY,
        3 => 1e-310,
        4 => (rng.below(2000) as f64 - 1000.0) / 2.0, // halves: rounding ties
        5 => f64::from_bits(0x7ff8_0000_0000_0000 | rng.below(1 << 20)),
        _ => {
            let e = 1023 + rng.below(2 * max_exp + 1) - max_exp;
            f64::from_bits(rng.u64() & ((1 << 52) - 1) | e << 52 | (rng.u64() & 1) << 63)
        }
    }
}

#[test]
fn random_arith_matches_rosetta() {
    let _g = testkit::lock();
    let Some(mut oracle) = GoldenOracle::start("x87_random_arith") else {
        eprintln!("SKIP: x86 oracle not available");
        return;
    };
    let src = format!(
        ".globl _arith\n_arith:\n{}\n.globl _conv\n_conv:\n{}\n.globl _zz_end\n_zz_end:\n",
        RANDOM_ARITH.replace("; ", "\n"),
        RANDOM_CONV.replace("; ", "\n")
    );
    let obj = testkit::assemble(&src).expect("assemble");
    let (_, mut snap) = initial();
    snap.gpr[reg::RSP] = testkit::window().data + 0x3f00;
    let mut failures = Vec::new();
    // (snippet, control words, exponent range of the operands)
    let runs: [(&str, &[u16], u64); 3] = [
        ("arith", &[0x027f, 0x007f], 40),
        ("arith", &[0x027f, 0x007f], 1023),
        ("conv", &[0x027f, 0x067f, 0x0a7f, 0x0e7f], 66),
    ];
    for (name, cws, max_exp) in runs {
        for &cwv in cws {
            for seed in 1..=16u64 {
                let mut rng = testkit::Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ cwv as u64);
                let mut data = vec![0u8; 0x4000];
                data[0..2].copy_from_slice(&cwv.to_le_bytes());
                for k in 0..128 {
                    let v = random_double(&mut rng, max_exp);
                    data[0x1000 + 8 * k..0x1008 + 8 * k].copy_from_slice(&v.to_le_bytes());
                }
                let case = Case {
                    name,
                    code: obj.func(name),
                    data: &data,
                    snap,
                    flag_mask: fl::ARITH,
                };
                let mut want = oracle.run(case.code, &data, &snap).expect("oracle");
                if name == "arith" {
                    mask_range_c1(&mut want.1);
                }
                for (mname, mode, cfg) in modes() {
                    let mut got = testkit::run_emulated(&case, mode, cfg).expect("emulator");
                    if name == "arith" {
                        mask_range_c1(&mut got.1);
                    }
                    // the JIT's native x87 arithmetic sets the host FPSR, where MXCSR's flags
                    // live while generated code runs (an accepted deviation: x87 code's flags
                    // may show in MXCSR); the interpreter keeps them apart
                    if mode == Mode::Jit {
                        got.0.mxcsr = (got.0.mxcsr & !0x3f) | (want.0.mxcsr & 0x3f);
                    }
                    let d = testkit::diff(&want, &got, fl::ARITH);
                    if !d.is_empty() {
                        let k = (0..data.len())
                            .find(|&k| want.1[k] != got.1[k])
                            .unwrap_or(0);
                        let ins = if k >= 0x2000 {
                            let slot = if name == "arith" { 112 } else { 48 };
                            let i = (k - 0x2000) / slot;
                            let a = f64::from_le_bytes(
                                data[0x1000 + 16 * i..][..8].try_into().unwrap(),
                            );
                            let b = f64::from_le_bytes(
                                data[0x1008 + 16 * i..][..8].try_into().unwrap(),
                            );
                            format!(" (pair {i}: {a:e}, {b:e}; byte {})", (k - 0x2000) % slot)
                        } else {
                            String::new()
                        };
                        failures.push(format!(
                            "{name} cw {cwv:#x} seed {seed} [{mname}]{ins}:\n{d}"
                        ));
                    }
                }
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{} mismatches:\n{}",
        failures.len(),
        failures.join("")
    );
}

/// Accuracy where Rosetta itself is off (its FYL2XP1 loses ~16 ulps for tiny x): checked
/// against values computed to 60 digits.
#[test]
fn transcendental_accuracy() {
    let _g = testkit::lock();
    let obj = assemble(std::iter::once((
        "acc",
        "fldl 0x10(%rsi); fldl 0xc0(%rsi); fyl2xp1; fstpl (%rdi)",
    )));
    let (data, snap) = initial();
    let case = Case {
        name: "acc",
        code: obj.func("acc"),
        data: &data,
        snap,
        flag_mask: fl::ARITH,
    };
    // 3 * log2(1 - 1e-5)
    let want = 0xbf06_b116_28fe_aa10u64;
    for (mname, mode, cfg) in modes() {
        let got = testkit::run_emulated(&case, mode, cfg).expect("run");
        let v = u64::from_le_bytes(got.1[0x400..0x408].try_into().unwrap());
        assert!(
            ulps(v, want) <= 1,
            "fyl2xp1 [{mname}]: {v:#x} want {want:#x}"
        );
    }
}

// ---------------------------------------------------------------------------------------------
// Unit tests (no oracle)

fn ext(m: u64, se: u16) -> [u8; 10] {
    let mut b = [0u8; 10];
    b[..8].copy_from_slice(&m.to_le_bytes());
    b[8..].copy_from_slice(&se.to_le_bytes());
    b
}

#[test]
fn ext80_round_trips_doubles() {
    let vals = [
        0.0,
        -0.0,
        1.0,
        -1.5,
        std::f64::consts::PI,
        f64::MAX,
        f64::MIN_POSITIVE,
        5e-324,
        -1e-310,
        f64::INFINITY,
        f64::NEG_INFINITY,
        1e300,
        123_456.789,
    ];
    for v in vals {
        let e = x87::f64_to_ext80(v);
        assert_eq!(x87::ext80_to_f64(&e).to_bits(), v.to_bits(), "{v:e}");
    }
    let nan = f64::from_bits(0x7ff8_0000_0000_1234);
    assert_eq!(
        x87::ext80_to_f64(&x87::f64_to_ext80(nan)).to_bits(),
        nan.to_bits()
    );
    let snan = f64::from_bits(0xfff0_0000_0000_0001);
    assert_eq!(
        x87::ext80_to_f64(&x87::f64_to_ext80(snan)).to_bits(),
        snan.to_bits()
    );
}

#[test]
fn ext80_encodings() {
    assert_eq!(x87::f64_to_ext80(1.0), ext(0x8000_0000_0000_0000, 0x3fff));
    assert_eq!(x87::f64_to_ext80(-2.0), ext(0x8000_0000_0000_0000, 0xc000));
    assert_eq!(
        x87::f64_to_ext80(f64::INFINITY),
        ext(0x8000_0000_0000_0000, 0x7fff)
    );
    assert_eq!(
        x87::f64_to_ext80(x87::INDEFINITE),
        ext(0xc000_0000_0000_0000, 0xffff)
    );
    // Smallest double subnormal: 2^-1074.
    assert_eq!(
        x87::f64_to_ext80(5e-324),
        ext(0x8000_0000_0000_0000, 16383 - 1074)
    );
    assert_eq!(
        x87::f64_to_ext80(std::f64::consts::PI),
        ext(0xc90f_daa2_2168_c000, 0x4000)
    );
}

#[test]
fn ext80_narrowing_rounds_to_nearest_even() {
    let one = 0x8000_0000_0000_0000u64;
    // 1 + 2^-53 (tie) -> 1.0; 1 + 3*2^-53 (tie) -> 1 + 2^-51; just above a tie rounds up.
    assert_eq!(x87::ext80_to_f64(&ext(one | 0x400, 0x3fff)), 1.0);
    assert_eq!(
        x87::ext80_to_f64(&ext(one | 0xc00, 0x3fff)),
        1.0 + f64::EPSILON * 2.0
    );
    assert_eq!(
        x87::ext80_to_f64(&ext(one | 0x401, 0x3fff)),
        1.0 + f64::EPSILON
    );
    // All ones rounds up to the next power of two.
    assert_eq!(x87::ext80_to_f64(&ext(u64::MAX, 0x3fff)), 2.0);
    // Overflow -> inf; tiny -> 0; double subnormals.
    assert_eq!(x87::ext80_to_f64(&ext(one, 0x43ff)), f64::INFINITY);
    assert_eq!(x87::ext80_to_f64(&ext(u64::MAX, 0x43fe)), f64::INFINITY);
    assert_eq!(x87::ext80_to_f64(&ext(one, 0x0001)), 0.0);
    assert_eq!(
        x87::ext80_to_f64(&ext(1, 0x8000)).to_bits(),
        (-0.0f64).to_bits()
    );
    assert_eq!(
        x87::ext80_to_f64(&ext(one, 16383 - 1023)),
        f64::MIN_POSITIVE / 2.0
    );
    assert_eq!(x87::ext80_to_f64(&ext(one, 16383 - 1075)), 0.0); // exactly half: even
    assert_eq!(
        x87::ext80_to_f64(&ext(one | 1, 16383 - 1075)),
        f64::from_bits(1)
    );
    // Unsupported encodings and NaNs.
    assert!(x87::ext80_to_f64(&ext(0x4000_0000_0000_0000, 0x3fff)).is_nan());
    assert!(x87::ext80_to_f64(&ext(0, 0x7fff)).is_nan());
    assert_eq!(
        x87::ext80_to_f64(&ext(0xc000_0000_0000_0000, 0xffff)).to_bits(),
        x87::INDEFINITE.to_bits()
    );
}

fn state_with_stack() -> CpuState {
    let mut c = CpuState::new();
    c.x87_cw_sw = 0x027f;
    // ST(0) = 1.5 (R6), ST(1) = 0 (R7), R0..R5 empty: TOP = 6.
    c.x87.top = 6;
    c.x87.st[6] = 1.5;
    c.x87.st[7] = 0.0;
    c.x87.st[0] = f64::INFINITY; // stale contents of an empty register
    c.x87.tags = 0b1100_0000;
    c.x87_cw_sw |= (6 << 11) << 16;
    c
}

#[test]
fn fsave_image_layout() {
    let c = state_with_stack();
    let img = x87::fsave_image(&c);
    assert_eq!(
        u32::from_le_bytes(img[0..4].try_into().unwrap()) & 0xffff,
        0x027f
    );
    assert_eq!(
        u32::from_le_bytes(img[4..8].try_into().unwrap()) & 0xffff,
        6 << 11
    );
    // Full tags: R7 zero (01), R6 valid (00), others empty (11).
    assert_eq!(
        u32::from_le_bytes(img[8..12].try_into().unwrap()) & 0xffff,
        0x4fff
    );
    assert_eq!(&img[28..38], &x87::f64_to_ext80(1.5));
    assert_eq!(&img[38..48], &x87::f64_to_ext80(0.0));
    assert_eq!(&img[48..58], &x87::f64_to_ext80(f64::INFINITY));
    let mut d = CpuState::new();
    x87::load_fsave_image(&mut d, &img);
    assert_eq!(d.x87, c.x87);
    assert_eq!(d.x87_cw_sw, c.x87_cw_sw);
}

#[test]
fn fxsave_image_layout() {
    let mut c = state_with_stack();
    c.mxcsr = 0x1fa0;
    for (k, x) in c.xmm.iter_mut().enumerate() {
        *x = [k as u64 * 3, !(k as u64)];
    }
    let img = x87::fxsave_image(&c, 16);
    assert_eq!(u16::from_le_bytes([img[0], img[1]]), 0x027f);
    assert_eq!(u16::from_le_bytes([img[2], img[3]]), 6 << 11);
    assert_eq!(img[4], 0b1100_0000);
    assert_eq!(u32::from_le_bytes(img[24..28].try_into().unwrap()), 0x1fa0);
    assert_eq!(u32::from_le_bytes(img[28..32].try_into().unwrap()), 0xffff);
    assert_eq!(&img[32..42], &x87::f64_to_ext80(1.5));
    assert_eq!(&img[48..58], &x87::f64_to_ext80(0.0));
    assert_eq!(&img[160 + 16 * 15..160 + 16 * 15 + 8], &45u64.to_le_bytes());
    let img8 = x87::fxsave_image(&c, 8);
    assert!(img8[160 + 16 * 8..].iter().all(|&b| b == 0));
    let mut d = CpuState::new();
    x87::load_fxsave_image(&mut d, &img, 16);
    assert_eq!(d.x87, c.x87);
    assert_eq!(d.x87_cw_sw, c.x87_cw_sw);
    assert_eq!(d.mxcsr, c.mxcsr);
    assert_eq!(d.xmm, c.xmm);
}

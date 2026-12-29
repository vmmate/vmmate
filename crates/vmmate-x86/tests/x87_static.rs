//! `Config::x87_static` (`VMMATE_X86_X87_STATIC`, docs/designs/x86-x87-static.md, step 1): x87
//! double runs that hold stores anywhere and move-only runs must leave exactly what the per-op
//! code and the interpreter leave (stack, tags, TOP, status word, memory, MXCSR, and the state at
//! a fault), also when a failure after a run's first store deoptimizes forward: the stores before
//! it are kept and none is done twice (a load after a store of the same bytes reads the new
//! ones). Bodies: m64/m32 mixes, integers, constants, register moves,
//! stores of computed values, aliasing loads and stores; operands with every edge a screen
//! leaves for; i386 (where the window below 4 GiB can be mapped, on macOS in the signed runner)
//! and x64.
//!
//! The calculations were written for this test. Checked
//! against the FCOM and FPREM pages extracted from Intel's Software Developer's Manual:
//! <https://www.felixcloutier.com/x86/fcom:fcomp:fcompp>, <https://www.felixcloutier.com/x86/fprem>.

use std::sync::atomic::Ordering::Relaxed;
use vmmate_x86::jit::{self, Config, fault};
use vmmate_x86::testkit::{self, Case, Rng, Snap};
use vmmate_x86::{Fault, Mode};

/// A polynomial with the 16 floats as coefficients, at the double at `$x` (32 instructions).
macro_rules! horner {
    ($x:literal, $out:literal) => {
        concat!(
            "flds 0(B); ",
            horner!(@ $x, 4 8 12 16 20 24 28 32 36 40 44 48 52 56 60),
            "fstpl ", $out, "(B)"
        )
    };
    (@ $x:literal, $($at:literal)*) => {
        concat!($("fmull ", $x, "(B); fadds ", $at, "(B); "),*)
    };
}

/// A row of four floats times the first four doubles (12 instructions).
macro_rules! row {
    ($a:literal, $b:literal, $c:literal, $d:literal, $out:literal) => {
        concat!(
            "flds ",
            $a,
            "(B); fmull 0x40(B); flds ",
            $b,
            "(B); fmull 0x48(B); faddp; flds ",
            $c,
            "(B); fmull 0x50(B); faddp; flds ",
            $d,
            "(B); fmull 0x58(B); faddp; fstps ",
            $out,
            "(B)"
        )
    };
}

/// How many of BODIES, from the first, are whole calculations.
const CALCS: usize = 28;

/// Run bodies; `B` is the data base register, `C` another one (set by `lea`). Data: 16 floats at
/// 0, 16 doubles at 0x40, four i32 at 0xc0, four i16 at 0xd0, 3.0 at 0xe0, the control word at
/// 0x3f0 (0x37f at 0x3f2), outputs at 0x200.
const BODIES: &[&str] = &[
    // The first CALCS entries are small whole calculations.
    // a cubic polynomial at f0, by Horner's rule
    "flds 4(B); fmuls 0(B); fadds 8(B); fmuls 0(B); fadds 12(B); fmuls 0(B); fadds 16(B); \
     fstps 0x200(B)",
    // three weighted samples: their sum and a third of it
    "fldl 0x40(B); fmull 0x48(B); fldl 0x50(B); fmull 0x58(B); fldl 0x60(B); fmull 0x68(B); \
     faddp; faddp; fstl 0x200(B); fdivl 0xe0(B); fstps 0x208(B)",
    // a circle of radius r: pi and pi*r stay on the stack for the circumference and the area
    "fldl 0x40(B); fldpi; fmul %st(1), %st; fld %st(0); fadd %st(0), %st; fstps 0x200(B); \
     fmul %st(1), %st; fstps 0x204(B); fmul %st(0), %st; fstpl 0x208(B)",
    // one temperature in three scales
    "flds 0(B); fld %st(0); fmuls 4(B); fadds 8(B); fstps 0x200(B); fld %st(0); fadds 12(B); \
     fstps 0x204(B); fstps 0x208(B)",
    // the determinant of a 2x2 matrix kept on the stack, which is then dropped
    "flds 0(B); flds 4(B); flds 8(B); flds 12(B); fld %st(3); fmul %st(1), %st; fld %st(3); \
     fmul %st(3), %st; fxch; fsub %st(1), %st; fstps 0x200(B); fstp %st(0); fstp %st(0); \
     fstp %st(0); fstp %st(0); fstp %st(0)",
    // three numbers rotated by exchanges, the sum of two, all dropped
    "fldl 0x40(B); fldl 0x48(B); fldl 0x50(B); fxch %st(2); fxch %st(1); fstl 0x200(B); \
     fld %st(2); fadd %st(1), %st; fstpl 0x208(B); fstp %st(0); fstp %st(0); fstp %st(0)",
    // a value held at an upper limit, scaled differently on either side of the branch
    "flds 0(B); fcoms 4(B); fnstsw %ax; test $0x41, %ah; jne 1f; fstp %st(0); flds 4(B); \
     fmuls 8(B); jmp 2f; 1: fmuls 12(B); 2: fadds 16(B); fstps 0x200(B)",
    // the larger of two numbers less the smaller, and its scaled value
    "fldl 0x40(B); fldl 0x48(B); fcom %st(1); fnstsw %ax; test $1, %ah; je 1f; fxch; \
     1: fsub %st(1), %st; fstl 0x200(B); fmull 0x50(B); fstpl 0x208(B); fstp %st(0); \
     mov %eax, 0x210(B)",
    // a quadratic's discriminant: a root where it is not negative, else its size
    "flds 4(B); fmul %st(0), %st; flds 0(B); fmuls 8(B); fadd %st(0), %st; fadd %st(0), %st; \
     fxch; fsub %st(1), %st; fstp %st(1); ftst; fnstsw %ax; test $1, %ah; jne 1f; fsqrt; \
     fsubs 4(B); fdivs 0(B); fstps 0x200(B); jmp 2f; 1: fchs; fstps 0x204(B); \
     2: mov %eax, 0x208(B)",
    // two neighbouring table entries, the index calculated between the operations
    "mov 0xc0(B), %ecx; and $7, %ecx; flds (%PB,%PC,4); fmuls 4(B); inc %ecx; \
     fadds (%PB,%PC,4); fstps 0x200(B); mov %ecx, 0x204(B)",
    // a checksum of integers beside a product and a sum that do not need it
    "mov 0xc0(B), %eax; flds 0(B); add 0xc4(B), %eax; fmuls 4(B); xor 0xc8(B), %eax; \
     fadds 8(B); shl $2, %eax; fstps 0x200(B); mov %eax, 0x204(B)",
    // integers stored and loaded again as numbers: a 32-bit one, a 16-bit one, a rounded one
    "mov 0xc0(B), %eax; sar $4, %eax; mov %eax, 0x200(B); fildl 0x200(B); fmuls 0(B); \
     fstps 0x204(B)",
    "movswl 0xd0(B), %edx; imul $3, %edx, %edx; mov %dx, 0x208(B); filds 0x208(B); \
     fildl 0xc4(B); fmulp; fstpl 0x210(B)",
    "fldl 0x40(B); fistpl 0x200(B); mov 0x200(B), %eax; add $1, %eax; mov %eax, 0x204(B); \
     fildl 0x204(B); fmuls 0(B); fadds 4(B); fstps 0x208(B)",
    // a running total kept in memory, then the mean
    "flds 0(B); fstps 0x200(B); flds 0x200(B); fadds 4(B); fstps 0x200(B); flds 0x200(B); \
     fadds 8(B); fstps 0x200(B); flds 0x200(B); fdivl 0xe0(B); fstps 0x204(B)",
    // a remainder through a stored product, then through a stored float
    "fldl 0x40(B); fmull 0x48(B); fstpl 0x200(B); fldl 0x50(B); fsubl 0x200(B); \
     fstps 0x208(B); flds 0x208(B); fstpl 0x210(B)",
    // operands of every size: a price with a quantity and a fee, a balance shared out
    "fldl 0x40(B); fmuls 0(B); fiaddl 0xc0(B); fimuls 0xd0(B); fstpl 0x200(B); filds 0xd2(B); \
     fsubs 4(B); fstps 0x208(B)",
    "fildl 0xc4(B); fdivl 0xe0(B); fadds 8(B); fimuls 0xd4(B); faddl 0x58(B); fstps 0x200(B); \
     fildl 0xc8(B); fstpl 0x208(B)",
    // SSE moves between the operations: a copied vector, a result handed over in memory
    "flds 0(B); fmuls 4(B); movups 0x10(B), %xmm0; fadds 8(B); movaps %xmm0, %xmm1; \
     fstps 0x200(B); movups %xmm1, 0x210(B)",
    "fldl 0x40(B); fmull 0x48(B); fstl 0x200(B); movsd 0x200(B), %xmm2; faddl 0x50(B); \
     movsd %xmm2, 0x208(B); fmull 0x58(B); fstpl 0x210(B)",
    // SSE arithmetic between them: halves of a dot product, a vector scaled beside a product
    "flds 0(B); fmuls 4(B); movss 8(B), %xmm0; mulss 12(B), %xmm0; fstps 0x200(B); \
     addss 0x200(B), %xmm0; movss %xmm0, 0x204(B); flds 0x204(B); fmuls 16(B); \
     fstps 0x208(B)",
    "movups 0(B), %xmm0; fldl 0x40(B); addps %xmm0, %xmm0; fmull 0x48(B); movups 0x10(B), %xmm1; \
     mulps %xmm1, %xmm0; faddl 0x50(B); movups %xmm0, 0x200(B); fstpl 0x210(B)",
    // functions with their arguments on the stack: a line at x, the length of a 2D vector (with
    // a local variable)
    "sub $16, %PS; mov 0(B), %eax; mov %eax, (%PS); mov 4(B), %eax; mov %eax, 4(%PS); \
     mov 8(B), %eax; mov %eax, 8(%PS); call 1f; fstps 0x200(B); add $16, %PS; jmp 2f; \
     1: push %PF; mov %PS, %PF; flds 2*PTR(%PF); fmuls 2*PTR+4(%PF); fadds 2*PTR+8(%PF); \
     pop %PF; ret; 2: nop",
    "sub $16, %PS; fldl 0x40(B); fstpl (%PS); fldl 0x48(B); fstpl 8(%PS); call 1f; \
     fstpl 0x200(B); add $16, %PS; jmp 2f; 1: push %PF; mov %PS, %PF; sub $16, %PS; \
     fldl 2*PTR(%PF); fmul %st(0), %st; fstpl -8(%PF); fldl 2*PTR+8(%PF); fmul %st(0), %st; \
     faddl -8(%PF); fsqrt; leave; ret; 2: nop",
    // long blocks: two polynomials of degree 15, a 4x4 matrix times a vector and its sum
    concat!(horner!(0x40, 0x200), "; ", horner!(0x48, 0x208)),
    concat!(
        row!(0, 4, 8, 12, 0x200),
        "; ",
        row!(16, 20, 24, 28, 0x204),
        "; ",
        row!(32, 36, 40, 44, 0x208),
        "; ",
        row!(48, 52, 56, 60, 0x20c),
        "; flds 0x200(B); fadds 0x204(B); fadds 0x208(B); fadds 0x20c(B); fstps 0x210(B)"
    ),
    // a point turned by an angle; an angle brought into range, then used
    "flds 8(B); fsin; flds 8(B); fcos; flds 0(B); fmul %st(1), %st; flds 4(B); \
     fmul %st(3), %st; fxch; fsub %st(1), %st; fstps 0x200(B); fstp %st(0); flds 0(B); \
     fmul %st(2), %st; flds 4(B); fmul %st(2), %st; faddp; fstps 0x204(B); fstp %st(0); \
     fstp %st(0)",
    "fldl 0xe0(B); fldl 0x40(B); fmuls 0(B); fadds 4(B); fprem; fnstsw %ax; \
     mov %eax, 0x208(B); fmuls 8(B); fadds 12(B); fstps 0x200(B); fmul %st(0), %st; \
     fstpl 0x210(B)",
    // (the entries below test single translator features)
    // doubles, and floats stored as doubles
    "fldl 0x40(B); fstpl 0x200(B); fldl 0x48(B); fstpl 0x208(B); flds 12(B); fstpl 0x210(B)",
    // doubles stored as floats (an FCVT that can round, overflow or underflow: a check each)
    "fldl 0x40(B); fstps 0x200(B); fldl 0x48(B); fstps 0x204(B); fldl 0x50(B); fstps 0x208(B)",
    // a swap through memory, then loads of the bytes just stored
    "flds 0(B); flds 4(B); fstps 0(B); fstps 4(B); flds 0(B); flds 4(B); fstps 0x200(B); \
     fstps 0x204(B)",
    "fldl 0x40(B); fldl 0x48(B); fstpl 0x40(B); fldl 0x40(B); fstpl 0x200(B); fstpl 0x48(B); \
     fldl 0x48(B); fstpl 0x208(B)",
    // arithmetic, then stores of its results with loads between (cut at the next operation)
    "flds 0(B); fmuls 4(B); flds 8(B); fmuls 12(B); fsts 0x200(B); flds 16(B); fstps 0x204(B); \
     faddp; fstps 0x208(B)",
    "fldl 0x40(B); fmull 0x48(B); fldl 0x50(B); fdivl 0x58(B); fstps 0x200(B); fsts 0x204(B); \
     fldl 0x60(B); fstpl 0x208(B); fstpl 0x210(B)",
    // dot and scale with stores in mid-sequence
    "flds 0(B); fmuls 4(B); fstps 0x200(B); flds 8(B); fmuls 12(B); fstps 0x204(B); flds 16(B); \
     fmuls 20(B); fstps 0x208(B)",
    // register moves and sign operations between stores
    "flds 0(B); flds 4(B); fxch; fstps 0x200(B); fchs; fsts 0x204(B); fld %st(0); fabs; \
     fstps 0x208(B); fstpl 0x210(B)",
    "fldl 0x40(B); fldl 0x48(B); fst %st(1); fstpl 0x200(B); fldl 0x50(B); fstp %st(1); \
     fstps 0x204(B)",
    // C1 after a store: read by FNSTSW right after it, after a load, after a second store
    "fldl 0x40(B); fsts 0x200(B); flds 4(B); fnstsw %ax; fstps 0x204(B); fstps 0x208(B)",
    "fldl 0x40(B); fmull 0x48(B); fsts 0x200(B); fnstsw %ax; fsts 0x204(B); fstpl 0x208(B)",
    "fldl 0x40(B); fldl 0x48(B); fstps 0x200(B); fsts 0x204(B); fnstsw %ax; fstpl 0x208(B)",
    // integers and constants
    "filds 0xd0(B); fstps 0x200(B); fildl 0xc0(B); fstps 0x204(B); fildl 0xc4(B); fstpl 0x208(B)",
    "fld1; fstps 0x200(B); fldz; fstpl 0x208(B); fld1; fchs; fstps 0x204(B); flds 0(B); \
     fstps 0x210(B)",
    // registers read first (the entry stack), stored, and left
    "fld %st(0); fstps 0x200(B); flds 0(B); fstl 0x208(B); fstps 0x204(B)",
    // guest flags live across runs
    "cmp $5, %ecx; flds 0(B); fstps 0x200(B); flds 4(B); fstps 0x204(B); setb %al; sete %dl; \
     fldl 0x40(B); fstps 0x208(B); fldl 0x48(B); fstpl 0x210(B); setbe %cl",
    // arithmetic after a store (Config::x87_static_arith): a square root, a compare, a zero
    // divisor and an overflow
    "flds 0(B); fmuls 4(B); fsts 0x200(B); fmuls 8(B); fadds 12(B); fstps 0x204(B); flds 16(B); \
     fmul %st(0), %st; fsqrt; fstps 0x208(B)",
    "fldl 0x40(B); fsts 0x200(B); fcoms 4(B); fldl 0x48(B); faddp; fstl 0x208(B); fcoms 0(B); \
     fnstsw %ax",
    "fldl 0x40(B); fstl 0x200(B); fdivl 0x58(B); fstpl 0x208(B); fldl 0x50(B); fmull 0x48(B); \
     fstps 0x204(B)",
    // a square root of the stored value in place (negative inputs: IE), then a store
    "flds 4(B); fsts 0x200(B); fsqrt; fstps 0x204(B)",
    "fldl 0x48(B); fchs; fstl 0x200(B); fsqrt; flds 0(B); faddp; fstpl 0x208(B)",
    // a deep stack where the stores' states use up the free slots
    "flds 0(B); flds 4(B); flds 8(B); flds 12(B); flds 16(B); fsts 0x200(B); faddp; \
     fsts 0x204(B); faddp; fsts 0x208(B); faddp; fsts 0x20c(B); faddp; fstps 0x210(B)",
    "fldl 0x40(B); fldl 0x48(B); fldl 0x50(B); fldl 0x58(B); fldl 0x60(B); fld %st(4); \
     fmul %st(1), %st; fstl 0x200(B); fadd %st(2), %st; fstl 0x208(B); fmul %st(3), %st; \
     fstpl 0x210(B); fxch %st(3); fstl 0x218(B); fmul %st(0), %st; fxch %st(1); fstl 0x220(B); \
     fadd %st(3), %st; fxch %st(4); fsts 0x228(B); fsub %st(2), %st; fstps 0x22c(B); \
     fmul %st(2), %st; fstpl 0x230(B); faddp; fstps 0x238(B); fmulp; fstpl 0x240(B); \
     fstps 0x248(B)",
    // Config::x87_short: a register compare after FXCH, a memory compare, FNSTSW m16
    // after two instructions
    "flds 0(B); flds 4(B); fxch %st(1); fcom %st(1); fnstsw %ax; mov %eax, 0x200(B); \
     fstps 0x204(B); fstps 0x208(B)",
    "flds 0(B); fcoms 4(B); fnstsw %ax; fld %st(0); fucomp %st(1); fnstsw 0x200(B); \
     fstps 0x204(B)",
    // moves and signs only, then loads of three kinds with an integer instruction after them
    "fldz; flds 0(B); fxch %st(1); fabs; fchs; fstps 0x200(B); fstps 0x204(B)",
    "flds 0(B); fildl 0xc0(B); fld1; mov %eax, %edx; fstp %st(0); fstp %st(0); fstps 0x200(B)",
    // arithmetic right before integer instructions (C1 and the check before the commit)
    "flds 0(B); fmuls 4(B); lea 0x200(B), C; fadds 8(B); fsts (C); fdivs 12(B); add $4, C; \
     fstps (C); fldl 0x40(B); fsqrt; mov %eax, %edx; fstpl 0x208(B)",
    // flags across an x87 group: CMP m,imm, then INC (CF kept), read after the run
    "flds 0(B); cmpl $7, 0xc0(B); fmuls 4(B); fadds 8(B); inc %edx; fstps 0x200(B); setb %al; \
     sete %cl",
    // MOVZX/MOVSX, shifts, NEG/NOT/XOR/TEST/SUB between groups
    "flds 0(B); movzwl 0xd0(B), %eax; fmuls 4(B); movswl 0xd2(B), %edx; shl $3, %eax; \
     sar $1, %edx; fadds 8(B); neg %eax; not %edx; xor %eax, %edx; test $1, %dl; \
     fstps 0x200(B); sub %edx, %eax; mov %eax, 0x204(B); fldl 0x40(B); fstpl 0x208(B)",
    // a mid-run m32 store's C1 (C1_MASK) carried over integer instructions, read by FNSTSW
    "fldl 0x40(B); fmull 0x48(B); fsts 0x200(B); lea 4(B), C; fmuls (C); mov %eax, 0x204(B); \
     fsts 0x208(B); fnstsw %ax",
    // PUSH m and POP r between operations
    "flds 0(B); PUSHM 0xc0(B); fmuls 4(B); pop %PD; fstps 0x200(B); mov %edx, 0x204(B); \
     flds 0x204(B); fstps 0x208(B)",
    // a compare's C3/C2/C0 across an integer commit
    "flds 0(B); fcoms 4(B); lea 0x200(B), C; flds 8(B); fstps (C); fnstsw %ax",
    // consecutive integer commits after a store, an integer stored and loaded by FILD
    "flds 0(B); fstps 0x200(B); mov 0xc0(B), %eax; add 0xc4(B), %eax; mov %eax, 0x204(B); \
     fildl 0x204(B); fmuls 4(B); fstps 0x208(B)",
    // Config::x87_neon: NEON_BODIES (FNSTSW and side-exit Jccs inside runs)
    NEON_BODIES[0],
    NEON_BODIES[1],
    NEON_BODIES[2],
    NEON_BODIES[3],
    NEON_BODIES[4],
    NEON_BODIES[5],
    NEON_BODIES[6],
    NEON_BODIES[7],
];

/// `Config::x87_neon`: FNSTSW AX/m16 with x87 after it (the status word with
/// the TOP the run has there, also when the stack is back at the entry's at the run's end or at a
/// later state's stub), and Jccs the block goes on after (`Config::nzcv_into_jcc`: the
/// all-on set): FCOMP + FNSTSW + TEST AH + JNE both ways with different x87 on each side, a Jcc
/// after pending arithmetic, after a spill, and a page fault on an integer instruction between
/// a Jcc and the next x87 instruction (the per-op code there runs outside the x87 zone). The
/// taken side reads MXCSR's FTZ/DAZ through SSE (`x87_neon_exits_exact`'s 0x9fc0).
const NEON_BODIES: &[&str] = &[
    "flds 0(B); flds 4(B); fcomps 8(B); fnstsw %ax; test $0x41, %ah; jne 1f; fmuls 12(B); \
     fstps 0x200(B); fldl 0x40(B); fstpl 0x208(B); mov %eax, 0x210(B); jmp 2f; 1: fadds 16(B); \
     fstps 0x204(B); movss 0x300(B), %xmm0; mulss %xmm0, %xmm0; movss %xmm0, 0x214(B); 2: nop",
    "flds 0(B); flds 4(B); fcom %st(1); fnstsw %ax; mov %eax, 0x200(B); fmulp; fstps 0x204(B)",
    "flds 0(B); flds 4(B); fcom %st(1); fnstsw %ax; fstp %st(0); fstps 0x200(B); \
     mov %eax, 0x204(B); flds 8(B); fstps 0x208(B)",
    "flds 0(B); fcoms 4(B); fnstsw 0x200(B); fld %st(0); fmuls 8(B); fstps 0x204(B); \
     fstps 0x208(B)",
    "flds 0(B); mov 0xc0(B), %ecx; fmuls 4(B); cmp $0, %ecx; jl 1f; fadds 8(B); \
     fstps 0x200(B); mov %eax, %edx; 1: movss 0x300(B), %xmm0; mulss %xmm0, %xmm0; \
     movss %xmm0, 0x214(B); nop",
    "flds 0(B); flds 4(B); flds 0(B); flds 4(B); flds 0(B); flds 4(B); fld %st(0); \
     fmul %st(1), %st; fsts 0x200(B); fmul %st(2), %st; fsts 0x204(B); fxch %st(3); \
     fmul %st(0), %st; fsts 0x208(B); fadd %st(4), %st; fmuls 8(B); fstps 0x20c(B); \
     fmul %st(1), %st; fmul %st, %st(2); cmpl $0, 0xc4(B); jl 1f; fldl 0x48(B); \
     fmul %st(2), %st; fstps 0x210(B); fstps 0x214(B); 1: nop; nop",
    "flds 0(B); fsts 0x200(B); fcoms 4(B); fnstsw %ax; test $0x41, %ah; jne 1f; \
     mov 0xc8(B), %edx; add $1, %edx; flds 8(B); fmuls 12(B); fstps 0x204(B); 1: nop; nop",
    "flds 0(B); fcoms 4(B); fnstsw %ax; test $1, %ah; je 1f; fld %st(0); fmuls 8(B); \
     fstps 0x204(B); fnstsw 0x208(B); cmpl $0, 0xc0(B); jg 1f; fadds 12(B); fstps 0x20c(B); \
     1: fstps 0x210(B); nop; nop",
    // a loop head (a region with the region lever: after its first fork, a forward Jcc into
    // a path of its own, the block goes on after a backward Jcc, a side exit): FCOMS + FNSTSW +
    // JNE out, x87 after it; then a Jcc after pending arithmetic with an integer load before
    // the next x87 instruction
    "mov $3, %ecx; jmp 2f; 1: fstps 0x220(B); movss 0x300(B), %xmm0; mulss %xmm0, %xmm0; \
     movss %xmm0, 0x214(B); jmp 3f; 2: cmp $0, %ecx; jl 4f; flds 0(B); fcoms 4(B); \
     fnstsw %ax; test $0x41, %ah; jne 1b; fld %st(0); fmuls 8(B); fstps 0x204(B); \
     fstp %st(0); dec %ecx; jnz 2b; jmp 3f; 4: dec %ecx; jmp 2b; 3: nop",
    "mov $3, %ecx; jmp 2f; 1: fstps 0x220(B); jmp 3f; 2: cmp $0, %ecx; jl 4f; flds 0(B); \
     fmuls 4(B); cmpl $0, 0xc0(B); jl 1b; mov 0xc4(B), %edx; fadds 8(B); fsts 0x204(B); \
     fstp %st(0); dec %ecx; jnz 2b; jmp 3f; 4: dec %ecx; jmp 2b; 3: nop",
];

/// Prefixes: none; SW.PE set by an inexact division (1/3); a stack six deep (pushes overflow);
/// 1/3 computed at 64-bit precision (a kept 80-bit value in ST(0)).
const PREFIXES: &[&str] = &[
    "",
    "fld1; fdivl 0xe0(B); fstp %st(0); nop; ",
    "fldz; fld1; fldz; fld1; fldz; fld1; ",
    "fldcw 0x3f2(B); fld1; fdivl 0xe0(B); fldcw 0x3f0(B); ",
];

fn asm(body: &str, bits32: bool) -> Vec<u8> {
    let (b, c, a) = if bits32 {
        ("%ebx", "%ecx", "%eax")
    } else {
        ("%rbx", "%rcx", "%rax")
    };
    // (stack operands: the pointer-sized registers and PUSH of memory)
    let (pa, pd, ps, pushm) = if bits32 {
        ("%eax", "%edx", "%esp", "pushl")
    } else {
        ("%rax", "%rdx", "%rsp", "pushq")
    };
    let src = format!(
        "{}_p:\n{}\n_e:\n",
        if bits32 { ".code32\n" } else { "" },
        body.replace("(B)", &format!("({b})"))
            .replace(", C;", &format!(", {c};"))
            .replace("(C)", &format!("({c})"))
            .replace("(A)", &format!("({a})"))
            .replace("%PA", pa)
            .replace("%PD", pd)
            .replace("%PS", ps)
            .replace("PUSHM", pushm)
            .replace("%PB", b)
            .replace("%PC", c)
            .replace("%PF", if bits32 { "%ebp" } else { "%rbp" })
            .replace("PTR", if bits32 { "4" } else { "8" })
            .replace("; ", "\n")
    );
    testkit::assemble(&src)
        .expect("assemble")
        .func("p")
        .to_vec()
}

fn window(bits32: bool) -> testkit::Window {
    if bits32 {
        testkit::window32()
    } else {
        testkit::window()
    }
}

struct Out {
    r: Result<(Snap, Vec<u8>), Fault>,
    x87: String,
    cw_sw: u32,
    rip: u64,
    fault_addr: u64,
    mxcsr: u64,
    /// the data window's first 0x400 bytes after the run (also after a fault)
    mem: Vec<u8>,
}

/// One run from the same state.
fn run(bits32: bool, code: &[u8], data: &[u8], mxcsr: u64, mode: Mode, cfg: Config) -> Out {
    let w = window(bits32);
    let mut s = Snap {
        rflags: 0x202,
        mxcsr,
        ..Snap::default()
    };
    s.gpr[3] = w.data;
    s.gpr[4] = w.data + 0x8000;
    let case = Case {
        name: "x87_static",
        code,
        data,
        snap: s,
        flag_mask: 0,
    };
    let r = if bits32 {
        testkit::run_emulated32(&case, mode, cfg)
    } else {
        testkit::run_emulated(&case, mode, cfg)
    };
    // SAFETY: the data window, owned under the test lock.
    let mem = unsafe { std::slice::from_raw_parts(w.data as *const u8, 0x400) }.to_vec();
    let mut c = testkit::last_state();
    for k in 0..8 {
        if c.x87.exact_mask & (0x101 << k) == 0 {
            c.x87.exact_m[k] = 0;
            c.x87.exact_se[k] = 0;
        }
    }
    Out {
        r,
        x87: format!("{:?}", c.x87),
        cw_sw: c.x87_cw_sw,
        rip: c.rip,
        fault_addr: c.fault_addr,
        mxcsr: c.mxcsr as u64,
        mem,
    }
}

/// `a` against `b` (a JIT): the same state; MXCSR exactly when `exact`, else a superset of the
/// interpreter's flags (the x87 fast paths leave the host's PE in MXCSR).
fn agree(what: &str, a: &Out, b: &Out, exact: bool) {
    match (&a.r, &b.r) {
        (Ok(x), Ok(y)) => {
            let mut y = y.clone();
            if !exact && y.0.mxcsr & x.0.mxcsr & 0x3f == x.0.mxcsr & 0x3f {
                y.0.mxcsr = (y.0.mxcsr & !0x3f) | (x.0.mxcsr & 0x3f);
            }
            let d = testkit::diff(x, &y, 0);
            assert!(d.is_empty(), "{what}:\n{d}");
            if exact {
                assert_eq!(x.0.mxcsr, y.0.mxcsr, "{what}: MXCSR");
            }
        }
        (Err(f), Err(g)) => {
            assert_eq!(f, g, "{what}: fault");
            assert_eq!(a.rip, b.rip, "{what}: fault RIP");
            if *f == Fault::PageFault {
                assert_eq!(a.fault_addr, b.fault_addr, "{what}: fault address");
            }
            if exact {
                assert_eq!(a.mxcsr, b.mxcsr, "{what}: MXCSR at the fault");
            }
            assert!(a.mem == b.mem, "{what}: memory at the fault");
        }
        (x, y) => panic!("{what}: {:?} vs {:?}", x.as_ref().err(), y.as_ref().err()),
    }
    assert_eq!((&a.x87, a.cw_sw), (&b.x87, b.cw_sw), "{what}: x87 state");
}

fn pick64(rng: &mut Rng, special: bool) -> f64 {
    let sign = if rng.below(2) == 0 { 1.0 } else { -1.0 };
    if special {
        return match rng.below(16) {
            0 => 0.0,
            1 => -0.0,
            2 => f64::from_bits(rng.below(1 << 52) + 1),
            3 => sign * f64::MAX,
            4 => sign * 1e300,
            5 => sign * 1e-300,
            6 => f64::INFINITY,
            7 => f64::NAN,
            8 => f64::from_bits(0xfff4_0000_0000_1234),
            9 => sign * f32::MAX as f64,
            10 => sign * f32::MAX as f64 * (1.0 + f64::EPSILON),
            11 => sign * f32::MIN_POSITIVE as f64 * 0.75,
            12 => sign * 2f64.powi(-149),
            13 => sign * 2f64.powi(-150) * 1.5,
            14 => sign * 3.4028235677973366e38,
            _ => sign * 1e-310,
        };
    }
    let m = 1.0 + (rng.below(1 << 52) as f64) / (1u64 << 52) as f64;
    let m = if rng.below(2) == 0 {
        (m as f32) as f64
    } else {
        m
    };
    sign * m * 2f64.powi(rng.below(40) as i32 - 20)
}

fn pick32(rng: &mut Rng, special: bool) -> f32 {
    let sign = if rng.below(2) == 0 { 1.0 } else { -1.0 };
    if special {
        return match rng.below(11) {
            0 => 0.0,
            1 => -0.0,
            2 => f32::from_bits(rng.below(1 << 23) as u32 + 1),
            3 => sign * f32::MAX,
            4 => sign * f32::MIN_POSITIVE,
            5 => f32::INFINITY,
            6 => f32::NEG_INFINITY,
            7 => f32::NAN,
            8 => f32::from_bits(0x7fa0_0001),
            9 => sign * 1e-30,
            _ => sign * 3.0e38,
        };
    }
    let m = 1.0 + (rng.below(1 << 23) as f32) / (1u32 << 23) as f32;
    sign * m * 2f32.powi(rng.below(24) as i32 - 12)
}

fn data(rng: &mut Rng, cw: u16, special: u64) -> Vec<u8> {
    let mut d = vec![0u8; 0x1000];
    let sp = |rng: &mut Rng| special != 0 && rng.below(special) == 0;
    for k in 0..16 {
        let s = sp(rng);
        d[4 * k..4 * k + 4].copy_from_slice(&pick32(rng, s).to_le_bytes());
        let s = sp(rng);
        d[0x40 + 8 * k..0x48 + 8 * k].copy_from_slice(&pick64(rng, s).to_le_bytes());
    }
    for k in 0..4 {
        let v: i32 = match rng.below(3) {
            0 => rng.u64() as i32,
            1 => (rng.u64() % 2001) as i32 - 1000,
            _ => (1 << 24) + 1,
        };
        d[0xc0 + 4 * k..0xc4 + 4 * k].copy_from_slice(&v.to_le_bytes());
        let h = (rng.u64() % 200) as i16 - 100;
        d[0xd0 + 2 * k..0xd2 + 2 * k].copy_from_slice(&h.to_le_bytes());
    }
    d[0xe0..0xe8].copy_from_slice(&3.0f64.to_le_bytes());
    d[0x3f0..0x3f2].copy_from_slice(&cw.to_le_bytes());
    d[0x3f2..0x3f4].copy_from_slice(&0x37fu16.to_le_bytes());
    d
}

/// The default, xtajit's x87 levers, and xtajit's all-on set (the last only under masked x87
/// exceptions), each with and without `x87_range`.
fn configs(all_on: bool) -> Vec<(&'static str, Config)> {
    let t1 = Config::default().with_levers("x87_t1").unwrap();
    let mut v = vec![("default", Config::default()), ("x87_t1", t1)];
    if all_on {
        v.push((
            "all-on",
            Config {
                native_fpcr: true,
                ec_ret_slot: true,
                fault_flags: true,
                split_lock_exact: true,
                fp_exceptions: vmmate_x86::fpx::Switch::On,
                ..t1.with_levers("every").unwrap()
            },
        ));
    }
    v.into_iter()
        .flat_map(|(n, c)| {
            [
                (n, c),
                (
                    n,
                    Config {
                        x87_range: true,
                        ..c
                    },
                ),
            ]
        })
        .collect()
}

fn on(cfg: Config, arith: bool) -> Config {
    Config {
        x87_f64: true,
        x87_static: true,
        x87_static_arith: arith,
        // (the engine's =2 has the short runs, G1 and NEON too;
        // NEON part E acts with x87_range)
        x87_short: arith,
        x87_g1: arith,
        x87_neon: arith,
        x87_neon_zone: arith,
        x87_neon_fcomi: arith,
        ..cfg
    }
}

/// Interpreter, the per-op JIT and the JIT with static runs, from the same state.
fn check(bits32: bool, arith: bool, body: &str, d: &[u8], mxcsr: u64, what: &str) {
    let code = asm(body, bits32);
    let i = run(bits32, &code, d, mxcsr, Mode::Interp, Config::default());
    let cw = u16::from_le_bytes([d[0x3f0], d[0x3f1]]);
    for (name, cfg) in configs(cw & 0x3f == 0x3f) {
        let r = if cfg.x87_range { " range" } else { "" };
        let off = run(bits32, &code, d, mxcsr, Mode::Jit, cfg);
        let st = run(bits32, &code, d, mxcsr, Mode::Jit, on(cfg, arith));
        agree(
            &format!("{what} [{name}{r}] interpreter vs per-op"),
            &i,
            &off,
            false,
        );
        agree(
            &format!("{what} [{name}{r}] interpreter vs static"),
            &i,
            &st,
            false,
        );
        agree(
            &format!("{what} [{name}{r}] per-op vs static"),
            &off,
            &st,
            true,
        );
    }
}

fn counters() -> [u64; 6] {
    [
        jit::X87_STATIC_RUNS.load(Relaxed),
        jit::X87_STATIC_STORES.load(Relaxed),
        jit::X87_STATIC_FORWARD_DEOPTS.load(Relaxed),
        jit::X87_F64_ROLLBACKS.load(Relaxed),
        jit::X87_STATIC_RETRIES.load(Relaxed),
        jit::X87_STATIC_SPILLS.load(Relaxed),
    ]
}

fn differential(bits32: bool, arith: bool) {
    fault::install_guest_faults();
    let _g = testkit::lock();
    // X87_STATIC_SAMPLES=n: every precision, rounding control and three exception masks n
    // times; unset: the served controls (0x27f, 0x07f) twice and one other per body and prefix
    let samples: Option<u64> = std::env::var("X87_STATIC_SAMPLES")
        .ok()
        .and_then(|v| v.parse().ok());
    let all: Vec<u16> = (0..4u16)
        .flat_map(|pc| {
            (0..4u16).flat_map(move |rc| {
                [0x3fu16, 0x1f, 0x3b].map(|mask| 0x40 | mask | pc << 8 | rc << 10)
            })
        })
        .collect();
    let c0 = counters();
    let short0 = jit::X87_SHORT_RUNS.load(Relaxed);
    let g10 = [
        jit::X87_G1_RUNS.load(Relaxed),
        jit::X87_G1_INTS.load(Relaxed),
        jit::X87_G1_RETRIES.load(Relaxed),
    ];
    let mut rng = Rng(0x0087_57a7 + bits32 as u64);
    let mut cases = 0;
    for (b, body) in BODIES.iter().enumerate() {
        for (p, pre) in PREFIXES.iter().enumerate() {
            let src = format!("fldcw 0x3f0(B); {pre}{body}");
            let controls: Vec<(u16, u64)> = match samples {
                Some(n) => all.iter().map(|&cw| (cw, n)).collect(),
                None => vec![
                    (0x27f, 2),
                    (0x07f, 2),
                    (all[rng.below(all.len() as u64) as usize], 1),
                ],
            };
            for (cw, n) in controls {
                for s in 0..n {
                    let d = data(&mut rng, cw, if s % 2 == 0 { 0 } else { 3 });
                    // (and NEON part E's: FTZ|DAZ with and without sticky flags, FTZ alone, a
                    // directed RC)
                    let mxcsr = [0x1f80u64, 0x1fa0, 0x1f90, 0x9fc0, 0x9fe0, 0x9f80, 0x3f80]
                        [rng.below(7) as usize];
                    check(
                        bits32,
                        arith,
                        &src,
                        &d,
                        mxcsr,
                        &format!("body {b} prefix {p} cw {cw:#x} mxcsr {mxcsr:#x} sample {s}"),
                    );
                    cases += 1;
                }
            }
        }
    }
    let c = counters();
    eprintln!(
        "x87_static differential bits32 {bits32} arith {arith}: {cases} cases, static runs {} \
         stores {} forward deopts {} rollbacks {} retries {} spills {}",
        c[0] - c0[0],
        c[1] - c0[1],
        c[2] - c0[2],
        c[3] - c0[3],
        c[4] - c0[4],
        c[5] - c0[5]
    );
    assert!(c[0] > c0[0], "no static run translated");
    assert!(c[1] > c0[1], "no store before a run's last instruction");
    assert!(c[2] > c0[2], "no forward deoptimization taken");
    assert!(c[3] > c0[3], "no rollback taken");
    assert_eq!(c[4], c0[4], "blocks translated again without double runs");
    assert!(!arith || c[5] > c0[5], "no store's state spilled");
    let short = jit::X87_SHORT_RUNS.load(Relaxed) - short0;
    eprintln!("x87_static differential bits32 {bits32} arith {arith}: short runs {short}");
    assert!(!arith || short > 0, "no short run translated");
    let g1 = [
        jit::X87_G1_RUNS.load(Relaxed) - g10[0],
        jit::X87_G1_INTS.load(Relaxed) - g10[1],
        jit::X87_G1_RETRIES.load(Relaxed) - g10[2],
    ];
    eprintln!(
        "x87_static differential bits32 {bits32} arith {arith}: g1 runs {} ints {} retries {}",
        g1[0], g1[1], g1[2]
    );
    assert!(
        !arith || g1[0] > 0,
        "no run with integer instructions translated"
    );
    assert_eq!(g1[2], 0, "blocks translated again without G1");
}

#[test]
fn x87_static_matches_i386() {
    if testkit::skip_i386() {
        return;
    }
    differential(true, false);
}

#[test]
fn x87_static_matches_x64() {
    differential(false, false);
}

/// Step 2's S1 (`Config::x87_static_arith`): arithmetic after a run's first store.
#[test]
fn x87_static_arith_matches_i386() {
    if testkit::skip_i386() {
        return;
    }
    differential(true, true);
}

#[test]
fn x87_static_arith_matches_x64() {
    differential(false, true);
}

/// Failures after a run's first store, each deoptimizing forward: a screen on a later load (a
/// denormal, an infinity, a NaN; the stores before kept, the swap's loads not done again on the
/// stored bytes), an FPSR check on a later store (a double too large or too small for a float),
/// and `Config::x87_range`'s tests; against the per-op code exactly.
#[test]
fn x87_static_forward_deopts_exact() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let bodies = [
        // the swap, then a load of a special value
        "flds 0(B); flds 4(B); fstps 0(B); fstps 4(B); flds 8(B); fstps 0x200(B); flds 0(B); \
         fstps 0x204(B)",
        // a later m64 load of a special value, then the store of a double as a float
        "flds 0(B); fstps 0x200(B); fldl 0x48(B); fstps 0x204(B); flds 4(B); fstps 0x208(B)",
        // the same after arithmetic after a store (Config::x87_static_arith)
        "flds 0(B); fstps 0x200(B); flds 4(B); fmuls 8(B); fstps 0x204(B); fldl 0x48(B); \
         fmuls 0(B); fstps 0x208(B)",
        // seven deep, in-place operations after stores until no slot is free: the special
        // m32 operand fails with a renamed state, the special m64 load after a spill and an
        // in-place write of the spilled register (its state reads that slot from the ST array)
        "flds 0(B); flds 4(B); flds 0(B); flds 4(B); flds 0(B); flds 4(B); fld %st(0); \
         fmul %st(1), %st; fsts 0x200(B); fmul %st(2), %st; fsts 0x204(B); fxch %st(3); \
         fmul %st(0), %st; fsts 0x208(B); fadd %st(4), %st; fmuls 8(B); fstps 0x20c(B); \
         fmul %st(1), %st; fmul %st, %st(2); fldl 0x48(B); fmul %st(2), %st; fstps 0x210(B); \
         fstps 0x214(B)",
        // Config::x87_g1: special operands after integer commits (their states read CS, TOP
        // and TAGS from memory), after arithmetic right before them
        "flds 0(B); push %PA; fmuls 4(B); lea 0x200(B), C; fmuls 8(B); fstps (C); pop %PD; \
         fldl 0x48(B); fstps 4(C)",
        "flds 0(B); fmuls 4(B); mov %eax, 0x200(B); flds 8(B); fmulp; fsts 0x204(B); \
         mov 0x200(B), %edx; fldl 0x48(B); faddp; fstps 0x208(B)",
    ];
    let specials32 = [f32::from_bits(1), f32::INFINITY, f32::NAN, 0.0, -0.0, 1.5];
    let specials64 = [
        1e300,
        -1e-300,
        f64::from_bits(1),
        f64::INFINITY,
        3e38,
        3.5e38,
        1.25,
    ];
    let mut cases = 0;
    let c0 = counters();
    for (bi, body) in bodies.iter().enumerate() {
        let code = asm(&format!("fldcw 0x3f0(B); {body}"), false);
        for k in 0..specials32.len().max(specials64.len()) {
            for cw in [0x27fu16, 0x07f, 0x37f] {
                for mxcsr in [0x1f80u64, 0x1fa0] {
                    let mut d = data(&mut Rng(0x5a + k as u64), cw, 0);
                    d[0..4].copy_from_slice(&1.5f32.to_le_bytes());
                    d[4..8].copy_from_slice(&(-2.25f32).to_le_bytes());
                    d[8..12].copy_from_slice(&specials32[k % specials32.len()].to_le_bytes());
                    d[0x48..0x50].copy_from_slice(&specials64[k % specials64.len()].to_le_bytes());
                    for (name, cfg) in configs(cw & 0x3f == 0x3f) {
                        let off = run(false, &code, &d, mxcsr, Mode::Jit, cfg);
                        let r = if cfg.x87_range { " range" } else { "" };
                        for arith in [false, true] {
                            let st = run(false, &code, &d, mxcsr, Mode::Jit, on(cfg, arith));
                            agree(
                                &format!(
                                    "body {bi} special {k} cw {cw:#x} [{name}{r}] arith {arith}"
                                ),
                                &off,
                                &st,
                                true,
                            );
                            cases += 1;
                        }
                    }
                }
            }
        }
    }
    let c = counters();
    eprintln!(
        "x87_static_forward_deopts_exact: {cases} cases, forward deopts {} spills {}",
        c[2] - c0[2],
        c[5] - c0[5]
    );
    assert!(c[2] > c0[2], "no forward deoptimization taken");
    assert_eq!(c[4], c0[4], "blocks translated again without double runs");
    assert!(c[5] > c0[5], "no store's state spilled");
}

/// A page fault on a run's load or store after its first store: raised from the per-op code at
/// that instruction with its state, the stores before it done once (memory compared); a fault on
/// the first store rolls back as before.
#[test]
fn x87_static_fault_after_store() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let bodies = [
        // on a later load
        "mov $0x10, %eax; flds 0(B); fstps 0x200(B); flds 4(B); fstps 0x204(B); flds (A); \
         fstps 0x208(B)",
        // on a later store, the value to store from a double (checked, C1 before it)
        "mov $0x10, %eax; fldl 0x40(B); fstps 0x200(B); fldl 0x48(B); fstps (A); flds 8(B); \
         fstps 0x208(B)",
        // on the last store, after arithmetic and a mid-run store
        "mov $0x10, %eax; flds 0(B); fmuls 4(B); flds 8(B); fmuls 12(B); fsts 0x200(B); \
         fxch; fstps (A)",
        // after arithmetic after a store (Config::x87_static_arith): on a memory operand, and on
        // a store
        "mov $0x10, %eax; flds 0(B); fstps 0x200(B); flds 4(B); fmuls 8(B); fadds (A); \
         fstps 0x204(B)",
        "mov $0x10, %eax; flds 0(B); fsts 0x200(B); fmuls 4(B); fadds 8(B); fstps (A)",
        // an in-place operation on a slot the store's state holds, then a fault (880 row 163 T1)
        "mov $0x10, %eax; flds 0(B); fsts 0x200(B); fsqrt; fadds (A); fstps 0x204(B)",
        "mov $0x10, %eax; flds 0(B); fsts 0x200(B); fchs; fmuls 4(B); fadds (A); fstps 0x204(B)",
        // seven deep until a store's state spills a slot, then the spilled register written in
        // place, then a fault: on a memory operand, and on a store
        "mov $0x10, %eax; flds 0(B); flds 4(B); flds 0(B); flds 4(B); flds 0(B); flds 4(B); \
         fld %st(0); fmul %st(1), %st; fsts 0x200(B); fmul %st(2), %st; fsts 0x204(B); \
         fxch %st(3); fmul %st(0), %st; fsts 0x208(B); fadd %st(4), %st; fstps 0x20c(B); \
         fmul %st(1), %st; fmul %st, %st(2); fadds (A); fstps 0x210(B)",
        "mov $0x10, %eax; flds 0(B); flds 4(B); flds 0(B); flds 4(B); flds 0(B); flds 4(B); \
         fld %st(0); fmul %st(1), %st; fsts 0x200(B); fmul %st(2), %st; fsts 0x204(B); \
         fxch %st(3); fmul %st(0), %st; fsts 0x208(B); fadd %st(4), %st; fstps 0x20c(B); \
         fmul %st(1), %st; fmul %st, %st(2); fstps (A)",
        // on the first store (the rollback)
        "mov $0x10, %eax; flds 0(B); fstps (A); flds 4(B); fstps 0x204(B); flds 8(B); \
         fstps 0x208(B)",
        // Config::x87_g1: on an integer load that is the run's first commit (the rollback), on
        // an integer store after a store, on an integer load after an integer commit and after
        // arithmetic (the state from memory, C1 of the operation before)
        "mov $0x10, %eax; flds 0(B); fmuls 4(B); mov (A), %edx; fstps 0x200(B)",
        "mov $0x10, %eax; flds 0(B); fsts 0x200(B); fmuls 4(B); mov %edx, (A); fstps 0x204(B)",
        "mov $0x10, %eax; flds 0(B); lea 0x200(B), C; fmuls 4(B); fsts (C); push %PD; \
         fadds 8(B); mov (A), %edx; fstps 4(C)",
        // Config::x87_g1: on the third and the second of consecutive integer commits (each
        // has its own state: the ones before it are not run again)
        "mov $0x10, %eax; flds 0(B); fstps 0x200(B); inc %ecx; add $1, %ecx; push %PD; \
         mov (A), %edx; flds 4(B); fstps 0x204(B)",
        "mov $0x10, %eax; flds 0(B); fstps 0x200(B); add $1, %ecx; mov (A), %edx; push %PD; \
         flds 4(B); fstps 0x204(B)",
    ];
    let c0 = counters();
    for (bi, body) in bodies.iter().enumerate() {
        let src = format!("fldcw 0x3f0(B); fld1; fdivl 0xe0(B); fstp %st(0); nop; {body}");
        let code = asm(&src, false);
        for cw in [0x27fu16, 0x07f] {
            let d = data(&mut Rng(0xfa17), cw, 0);
            for (name, cfg) in [
                ("default", Config::default()),
                (
                    "range",
                    Config {
                        x87_range: true,
                        ..Config::default()
                    },
                ),
            ] {
                let off = run(false, &code, &d, 0x1fa0, Mode::Jit, cfg);
                for arith in [false, true] {
                    let st = run(false, &code, &d, 0x1fa0, Mode::Jit, on(cfg, arith));
                    assert_eq!(
                        st.r.as_ref().err(),
                        Some(&Fault::PageFault),
                        "body {bi} [{name}] arith {arith}"
                    );
                    agree(
                        &format!("body {bi} cw {cw:#x} [{name}] arith {arith}"),
                        &off,
                        &st,
                        true,
                    );
                }
            }
        }
    }
    let c = counters();
    eprintln!(
        "x87_static_fault_after_store: forward deopts {} rollbacks {}",
        c[2] - c0[2],
        c[3] - c0[3]
    );
    assert!(c[2] > c0[2], "no fault deoptimized forward");
    assert!(c[3] > c0[3], "the first store's fault did not roll back");
}

/// The run table of a dropped block (the `dead` path, x86-x87-f64.md's open gap): a guest fault
/// on a thread still inside it finds its rollbacks and forward deoptimizations, in this cache
/// and after the cache is retired.
#[test]
fn x87_static_dead_block_rows() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let w = testkit::window();
    let code = asm(
        "flds 0(B); fstps 0x200(B); flds 4(B); fstps 0x204(B); flds 8(B); fstps 0x208(B); \
         mov %eax, %ecx",
        false,
    );
    // SAFETY: the window's code region, under the lock.
    unsafe {
        let c = std::slice::from_raw_parts_mut(w.code as *mut u8, code.len() + 16);
        c.fill(0xcc);
        c[..code.len()].copy_from_slice(&code);
    }
    let mut j = jit::Jit::new(on(Config::default(), false));
    assert!(jit::compile_now(&mut j, w.code), "translates");
    let (host, words) = jit::test_block_host(&j, w.code).expect("the block");
    let n = words.len();
    assert_eq!(words[n - 1], 0xd3f, "a run table");
    let rows = words[n - 2] as usize;
    assert!(rows >= 2, "forward rows and the run's own");
    let row = |r: usize| &words[n - 2 - 4 * rows + 4 * r..][..4];
    let want: Vec<(usize, Option<usize>)> = (0..rows)
        .map(|r| (host + row(r)[0] as usize, Some(host + row(r)[2] as usize)))
        .collect();
    let got = |j: &jit::Jit| -> Vec<(usize, Option<usize>)> {
        want.iter()
            .map(|&(pc, _)| (pc, jit::test_rollback_at(j, pc)))
            .collect()
    };
    assert_eq!(got(&j), want, "live");
    // (a forward row's stub is not the run's rollback)
    assert_ne!(want[0].1, want[rows - 1].1);
    assert!(j.invalidate(w.code, 1), "dropped");
    assert!(jit::test_block_host(&j, w.code).is_none());
    assert_eq!(got(&j), want, "dropped");
    jit::replace_cache_now(&mut j);
    assert_eq!(got(&j), want, "dropped, cache retired");
}

/// MAX_RUN's worst forms in one 64-instruction i386 block, under the all-on set with
/// `x87_pc64` and `=2`: 63 memory-operand additions (three variants: 24, 53 and 64 bits) and
/// load-multiply-store groups (a store's state each); one run each, and the guard's TBZs reach
/// the per-op code (`x87_f64_begin`'s debug check at 24 KB of passes, `fix_tbz` at 32 KB).
#[test]
fn x87_static_long_run_reach() {
    let _g = testkit::lock();
    let w = testkit::window();
    let adds = format!("flds 0(B); {}", ["fadds 4(B)"; 63].join("; "));
    let groups = format!(
        "{}; flds 0(B)",
        ["flds 0(B); fmuls 4(B); fstps 0x200(B)"; 21].join("; ")
    );
    let t1 = Config::default().with_levers("x87_t1").unwrap();
    let cfg = Config {
        native_fpcr: true,
        fault_flags: true,
        fp_exceptions: vmmate_x86::fpx::Switch::On,
        x87_f64: true,
        x87_range: true,
        x87_pc64: true,
        bits32: true,
        x87_static: true,
        x87_static_arith: true,
        ..t1.with_levers("every").unwrap()
    };
    for (name, body) in [("adds", adds), ("groups", groups)] {
        let code = asm(&body, true);
        // SAFETY: the window's code region, under the lock.
        unsafe {
            let c = std::slice::from_raw_parts_mut(w.code as *mut u8, code.len() + 16);
            c.fill(0xcc);
            c[..code.len()].copy_from_slice(&code);
        }
        let (r0, f0) = (
            jit::X87_STATIC_RUNS.load(Relaxed),
            jit::X87_F64_RUNS.load(Relaxed),
        );
        let mut j = jit::Jit::new(cfg);
        assert!(jit::compile_now(&mut j, w.code), "{name}: translates");
        let (_, words) = jit::test_block_host(&j, w.code).expect("the block");
        let runs = jit::X87_STATIC_RUNS.load(Relaxed) - r0 + jit::X87_F64_RUNS.load(Relaxed) - f0;
        eprintln!(
            "x87_static_long_run_reach {name}: {} words, {runs} runs",
            words.len()
        );
        assert!(runs >= 1, "{name}: no run");
    }
}

/// A run whose passes the guard's TBZs cannot reach (over 32 KB; here the reach is lowered to 16
/// words) falls back instead of aborting at translation: the block is translated again without
/// double runs (`X87_STATIC_RETRIES`) and leaves what the interpreter and the per-op code leave.
#[test]
fn x87_static_tbz_fallback() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let r0 = jit::X87_STATIC_RETRIES.load(Relaxed);
    jit::X87_TBZ_REACH.store(16, Relaxed);
    let res = std::panic::catch_unwind(|| {
        for body in &BODIES[BODIES.len() - 2..] {
            for cw in [0x27fu16, 0x07f] {
                let d = data(&mut Rng(0x7b2), cw, 0);
                let src = format!("fldcw 0x3f0(B); {body}");
                check(false, true, &src, &d, 0x1f80, "tbz fallback");
            }
        }
    });
    jit::X87_TBZ_REACH.store(1 << 13, Relaxed);
    res.unwrap();
    assert!(
        jit::X87_STATIC_RETRIES.load(Relaxed) > r0,
        "no block translated again without double runs"
    );
}

fn neon_counters() -> [u64; 6] {
    [
        jit::X87_NEON_JCC.load(Relaxed),
        jit::X87_NEON_FNSTSW.load(Relaxed),
        jit::X87_NEON_RETRIES.load(Relaxed),
        jit::X87_NEON_SIDE_EXITS.load(Relaxed),
        jit::X87_G1_RETRIES.load(Relaxed),
        jit::X87_STATIC_RETRIES.load(Relaxed),
    ]
}

/// `Config::x87_neon`: NEON_BODIES against the per-op code exactly, under the
/// default MXCSRs and DAZ|FTZ (0x9fc0, unlike the typical game MXCSRs 0x1fbd, 0x1fb5 and
/// 0x1fa1; a side exit leaves the x87 zone, and the SSE on its taken side flushes a
/// denormal product), in xtajit's all-on set and x87_t1 with nzcv_jcc
/// and zone_links (the two that hold Jccs), with and without x87_range; then page faults on an
/// integer instruction after a run's Jcc (a forward state entering per-op code outside the x87
/// zone) and on FNSTSW m16 (the first commit's rollback after the status word's store, and a
/// forward state after a store).
#[test]
fn x87_neon_exits_exact() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let t1 = Config::default()
        .with_levers("x87_t1,nzcv_jcc,zone_links")
        .unwrap();
    let mut cfgs = configs(true);
    cfgs.push(("x87_t1 nzcv_jcc", t1));
    cfgs.push((
        "x87_t1 nzcv_jcc",
        Config {
            x87_range: true,
            ..t1
        },
    ));
    // (outside regions a block goes on after a Jcc only into another Jcc: the Jccs a run holds
    // are a region's side exits)
    let rg = Config::default()
        .with_levers("x87_t1,every,region,x87_neon_jcc")
        .unwrap();
    cfgs.push(("x87_t1 every region", rg));
    cfgs.push((
        "x87_t1 every region",
        Config {
            x87_range: true,
            ..rg
        },
    ));
    let n0 = neon_counters();
    let regions0 = jit::REGIONS.load(Relaxed);
    let mut rng = Rng(0x0988_a000);
    let mut cases = 0;
    // (passes that ran to their join, per body: `Config::x87_count_joins`)
    let mut joined = vec![0u64; NEON_BODIES.len()];
    for (b, body) in NEON_BODIES.iter().enumerate() {
        for (p, pre) in PREFIXES.iter().enumerate() {
            let code = asm(&format!("fldcw 0x3f0(B); {pre}{body}"), false);
            for cw in [0x27fu16, 0x07f] {
                for mxcsr in [0x1f80u64, 0x9fc0, 0x1fa0, 0x1fc0, 0x9f80] {
                    for s in 0..2 {
                        let mut d = data(&mut rng, cw, if s == 0 { 0 } else { 3 });
                        d[0x300..0x304].copy_from_slice(&1e-20f32.to_le_bytes());
                        for &(name, cfg) in &cfgs {
                            let r = if cfg.x87_range { " range" } else { "" };
                            let off = run(false, &code, &d, mxcsr, Mode::Jit, cfg);
                            let j = jit::X87_F64_JOINS.load(Relaxed);
                            let counted = Config {
                                x87_count_joins: true,
                                ..on(cfg, true)
                            };
                            let st = run(false, &code, &d, mxcsr, Mode::Jit, counted);
                            joined[b] += jit::X87_F64_JOINS.load(Relaxed) - j;
                            agree(
                                &format!(
                                    "neon body {b} prefix {p} cw {cw:#x} mxcsr {mxcsr:#x} \
                                     sample {s} [{name}{r}]"
                                ),
                                &off,
                                &st,
                                true,
                            );
                            cases += 1;
                        }
                    }
                }
            }
        }
    }
    let none: Vec<usize> = (0..joined.len()).filter(|&b| joined[b] == 0).collect();
    assert!(
        none.is_empty(),
        "neon bodies whose passes never reached their join: {none:?} (joins {joined:?})"
    );
    let faults = [
        "mov $0x10, %ecx; flds 0(B); fsts 0x200(B); fcoms 4(B); fnstsw %ax; test $0x41, %ah; \
         jne 1f; mov (C), %edx; flds 8(B); fstps 0x204(B); 1: nop; nop",
        "mov $0x10, %ecx; flds 0(B); fcoms 4(B); fnstsw %ax; test $0x41, %ah; jne 1f; \
         add $1, %edx; mov %edx, (C); fld %st(0); fstps 0x204(B); 1: nop; nop",
        "mov $0x10, %ecx; flds 0(B); flds 4(B); fcom %st(1); fnstsw (C); fmulp; fstps 0x204(B); \
         nop",
        "mov $0x10, %ecx; flds 0(B); fstps 0x208(B); flds 4(B); fcoms 8(B); fnstsw (C); \
         fstps 0x204(B); nop",
    ];
    let mut faulted = 0;
    for (b, body) in faults.iter().enumerate() {
        let code = asm(
            &format!("fldcw 0x3f0(B); fld1; fdivl 0xe0(B); fstp %st(0); nop; {body}"),
            false,
        );
        for cw in [0x27fu16, 0x07f] {
            for mxcsr in [0x1fa0u64, 0x9fc0] {
                for k in 0..4 {
                    let d = data(&mut Rng(0xfa17 + k), cw, 0);
                    for &(name, cfg) in &cfgs {
                        let r = if cfg.x87_range { " range" } else { "" };
                        let off = run(false, &code, &d, mxcsr, Mode::Jit, cfg);
                        let st = run(false, &code, &d, mxcsr, Mode::Jit, on(cfg, true));
                        faulted += st.r.is_err() as usize;
                        agree(
                            &format!("neon fault {b} cw {cw:#x} mxcsr {mxcsr:#x} [{name}{r}]"),
                            &off,
                            &st,
                            true,
                        );
                        cases += 1;
                    }
                }
            }
        }
    }
    let n = neon_counters();
    eprintln!(
        "x87_neon_exits_exact: {cases} cases, {faulted} faulted, regions {}, jcc {} fnstsw {} \
         retries {} side exits {} (g1 retries {} static retries {})",
        jit::REGIONS.load(Relaxed) - regions0,
        n[0] - n0[0],
        n[1] - n0[1],
        n[2] - n0[2],
        n[3] - n0[3],
        n[4] - n0[4],
        n[5] - n0[5]
    );
    // (a run's Jccs are a region's side exits: no region forms in macOS's test window, whose
    // code is written in place; the Jcc half is exercised where tests/xregion.rs runs)
    assert!(n[1] > n0[1], "no FNSTSW translated inside a run");
    assert_eq!(n[2], n0[2], "blocks translated again without NEON");
    assert_eq!(n[4], n0[4], "blocks translated again without G1");
    assert_eq!(n[5], n0[5], "blocks translated again without double runs");
    assert!(faulted > 0, "no page fault raised");
}

/// `Config::x87_neon_zone` bodies: a run, then per-op x87 (FRNDINT) and SSE
/// after it (the per-op code's zone opens after the run's join and closes before the SSE, which
/// flushes a denormal product under FTZ); per-op x87 and SSE before a run that reads registers
/// first (a denormal there must fail the guard under FPCR.FZ: one register, and two, where the
/// zero mask decides); a run whose division by a special operand deoptimizes forward after its
/// stores into per-op code inside the zone, joined by FRNDINT and SSE; a short run whose
/// multiplication's FMA residual (C1) is tiny for operands near 2^-500 (the certificate's margin).
const ZONE_BODIES: &[&str] = &[
    "flds 0(B); fmuls 4(B); fstps 0x200(B); flds 8(B); fadds 12(B); fstps 0x204(B); \
     fldl 0x40(B); fmull 0x48(B); fstpl 0x208(B); fld1; frndint; fstps 0x210(B); \
     movss 0x300(B), %xmm0; mulss %xmm0, %xmm0; movss %xmm0, 0x214(B)",
    "fldl 0x40(B); movss 0x300(B), %xmm0; mulss %xmm0, %xmm0; movss %xmm0, 0x214(B); \
     fld %st(0); fmuls 4(B); fadds 8(B); fstps 0x204(B); fstpl 0x208(B); \
     movss 0x300(B), %xmm1; mulss %xmm1, %xmm1; movss %xmm1, 0x218(B)",
    "fldl 0x48(B); fldl 0x40(B); movss 0x300(B), %xmm0; mulss %xmm0, %xmm0; \
     movss %xmm0, 0x214(B); fmul %st(1), %st; fstps 0x204(B); fstpl 0x208(B); \
     movss 0x300(B), %xmm1; mulss %xmm1, %xmm1; movss %xmm1, 0x218(B)",
    "flds 0(B); fstps 0x200(B); flds 4(B); fmuls 8(B); fstps 0x204(B); flds 12(B); \
     fdivs 16(B); fstps 0x208(B); fldz; frndint; fstps 0x20c(B); movss 0x300(B), %xmm0; \
     mulss %xmm0, %xmm0; movss %xmm0, 0x214(B)",
    "fldl 0x40(B); fldl 0x48(B); fmulp; nop; movss 0x300(B), %xmm0; mulss %xmm0, %xmm0; \
     movss %xmm0, 0x214(B)",
];

/// MXCSRs for part E: the defaults (games often run 0x1fbd, 0x1fb5, 0x1fa1: default
/// controls with sticky flags), FTZ|DAZ with and without sticky flags, FTZ alone
/// (IDE: the entry check fails), DAZ alone (the interpreter), a directed RC (the entry check
/// fails), FTZ|DAZ with ZM unmasked (the entry check fails under the hardware trap stubs only),
/// FTZ|DAZ with every exception unmasked.
const ZONE_MXCSRS: &[u64] = &[
    0x1f80, 0x1fa0, 0x9fc0, 0x9fe0, 0x9ff0, 0x9f80, 0x1fc0, 0x3f80, 0x9dc0, 0x8040,
];

fn zone_counters() -> [u64; 6] {
    [
        jit::X87_NEON_ZONE_RUNS.load(Relaxed),
        jit::X87_NEON_ZONE_ENTRIES.load(Relaxed),
        jit::X87_F64_SKIPS.load(Relaxed),
        jit::X87_STATIC_RETRIES.load(Relaxed),
        jit::X87_G1_RETRIES.load(Relaxed),
        jit::X87_NEON_RETRIES.load(Relaxed),
    ]
}

/// `Config::x87_neon_zone`: BODIES, NEON_BODIES and ZONE_BODIES against the
/// per-op code exactly (stack, status word, memory, MXCSR's sticky flags) under ZONE_MXCSRS, in
/// the default levers, x87_t1 and xtajit's all-on set (the hardware trap stubs), with and without
/// x87_range; special operands in every other sample (denormals, zeros, infinities, NaNs).
#[test]
fn x87_neon_zone_exact() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let cfgs = configs(true);
    let z0 = zone_counters();
    let mut rng = Rng(0x0988_e000);
    let mut cases = 0;
    let bodies: Vec<(&str, usize, &str)> = BODIES
        .iter()
        .enumerate()
        .map(|(b, s)| ("body", b, *s))
        .chain(NEON_BODIES.iter().enumerate().map(|(b, s)| ("neon", b, *s)))
        .chain(ZONE_BODIES.iter().enumerate().map(|(b, s)| ("zone", b, *s)))
        .collect();
    // (passes that ran to their join, per body: `Config::x87_count_joins`)
    let mut joined = vec![0u64; bodies.len()];
    for (bi, &(kind, b, body)) in bodies.iter().enumerate() {
        // (every body under every prefix: some run only with an entry stack the prefix leaves)
        for (m, &mxcsr) in ZONE_MXCSRS.iter().enumerate() {
            let p = (bi + m) % PREFIXES.len();
            let code = asm(&format!("fldcw 0x3f0(B); {}{body}", PREFIXES[p]), false);
            for s in 0..2 {
                let cw = [0x27fu16, 0x07f][s];
                let mut d = data(&mut rng, cw, if s == 0 { 0 } else { 3 });
                d[0x300..0x304].copy_from_slice(&1e-20f32.to_le_bytes());
                for &(name, cfg) in &cfgs {
                    if cw & 0x3f != 0x3f && name == "all-on" {
                        continue;
                    }
                    let r = if cfg.x87_range { " range" } else { "" };
                    let off = run(false, &code, &d, mxcsr, Mode::Jit, cfg);
                    let j = jit::X87_F64_JOINS.load(Relaxed);
                    let counted = Config {
                        x87_count_joins: true,
                        ..on(cfg, true)
                    };
                    let st = run(false, &code, &d, mxcsr, Mode::Jit, counted);
                    joined[bi] += jit::X87_F64_JOINS.load(Relaxed) - j;
                    agree(
                        &format!(
                            "{kind} {b} prefix {p} cw {cw:#x} mxcsr {mxcsr:#x} sample {s} \
                             [{name}{r}]"
                        ),
                        &off,
                        &st,
                        true,
                    );
                    cases += 1;
                }
            }
        }
    }
    let z = zone_counters();
    eprintln!(
        "x87_neon_zone_exact: {cases} cases, zone-free runs {} entries {} skips {} (static \
         retries {} g1 retries {} neon retries {})",
        z[0] - z0[0],
        z[1] - z0[1],
        z[2] - z0[2],
        z[3] - z0[3],
        z[4] - z0[4],
        z[5] - z0[5]
    );
    let none: Vec<_> = (0..bodies.len())
        .filter(|&i| joined[i] == 0)
        .map(|i| (bodies[i].0, bodies[i].1))
        .collect();
    assert!(
        none.is_empty(),
        "bodies whose passes never reached their join: {none:?} (joins {joined:?})"
    );
    assert!(z[0] > z0[0], "no zone-free run translated");
    assert!(
        !cfg!(debug_assertions) || z[1] > z0[1],
        "no certified pass entered under the guest's FPCR"
    );
    assert_eq!(z[3], z0[3], "blocks translated again without double runs");
    assert_eq!(z[4], z0[4], "blocks translated again without G1");
    assert_eq!(z[5], z0[5], "blocks translated again without NEON");
}

/// `Config::x87_neon_zone`: the entry check. A certified run (and ZONE_BODIES' directed cases:
/// a denormal register read first, alone and beside a normal one, and operands near 2^-500
/// whose product's FMA residual is a denormal) enters its certified pass under the guest's FPCR
/// exactly where that FPCR computes as the default for it (RC nearest, no IDE, and with the
/// hardware trap stubs IM/DM/ZM/OM masked); else the per-op code. Each against the per-op code
/// exactly.
#[test]
fn x87_neon_zone_entry_check() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let t1 = Config::default().with_levers("x87_t1").unwrap();
    let hw = Config {
        native_fpcr: true,
        fault_flags: true,
        fp_exceptions: vmmate_x86::fpx::Switch::On,
        ..t1.with_levers("every").unwrap()
    };
    // (SW.PE set first, as in typical runs: with MXCSR.PE set and SW.PE clear a 53-bit run
    // takes the per-op code whatever the zone; the SSE after it closes the zone the per-op
    // division opened)
    let plain = "fld1; fdivl 0xe0(B); fstp %st(0); movss 0x300(B), %xmm0; flds 0(B); \
                 fmuls 4(B); fadds 8(B); fstps 0x200(B); fldl 0x40(B); fmull 0x48(B); \
                 fstpl 0x208(B); nop";
    // (Config::fp_exceptions, on by default, builds the hardware trap stubs: build_stubs)
    let plain_stubs = Config {
        fp_exceptions: vmmate_x86::fpx::Switch::Off,
        ..t1
    };
    // (mxcsr, entered with the hardware trap stubs, entered without)
    let expect = [
        (0x1f80u64, true, true),
        (0x1fa0, true, true),
        (0x9fc0, true, true),
        (0x9ff0, true, true),
        (0x9f80, false, false),
        (0x1fc0, false, false),
        (0x3f80, false, false),
        (0x5f80, false, false),
        (0x9dc0, false, true),
        (0x9bc0, false, true),
        (0x97c0, false, true),
        // (reserved bits: bit 22 beside RC down, which fpcr_stub reads; bit 16 beside IM
        // unmasked, which the hardware stubs' mask test alone would take for IM masked)
        (0x0040_3f80, false, false),
        (0x0001_1f00, false, false),
    ];
    let mut rng = Rng(0x0988_e001);
    let mut bad = Vec::new();
    for (name, base) in [("all-on", hw), ("x87_t1", t1), ("fpx_off", plain_stubs)] {
        let cfg = on(
            Config {
                x87_range: true,
                ..base
            },
            true,
        );
        for &(mxcsr, in_hw, in_plain) in &expect {
            let code = asm(&format!("fldcw 0x3f0(B); {plain}"), false);
            let d = data(&mut rng, 0x27f, 0);
            let z0 = zone_counters();
            let off = run(false, &code, &d, mxcsr, Mode::Jit, base);
            let st = run(false, &code, &d, mxcsr, Mode::Jit, cfg);
            agree(&format!("entry {mxcsr:#x} [{name}]"), &off, &st, true);
            let z = zone_counters();
            let want = if name == "fpx_off" { in_plain } else { in_hw };
            let got = (z[0] - z0[0], z[1] - z0[1]);
            println!(
                "entry {mxcsr:#x} [{name}]: zone-free runs {} entries {} (want entered {want})",
                got.0, got.1
            );
            // (DAZ alone runs the interpreter, and under Config::fp_exceptions so does UM
            // unmasked: nothing translated)
            let interp = mxcsr == 0x1fc0 || (name != "fpx_off" && mxcsr == 0x97c0);
            if !interp && got.0 == 0 {
                bad.push(format!("{mxcsr:#x} [{name}]: no zone-free run"));
            }
            if cfg!(debug_assertions) && (got.1 > 0) != want {
                bad.push(format!(
                    "{mxcsr:#x} [{name}]: entered {} want {want}",
                    got.1 > 0
                ));
            }
        }
        // directed operands under FTZ|DAZ: each must leave the per-op code's state and flags
        let tiny = |d: &mut Vec<u8>, at: usize, v: f64| {
            d[at..at + 8].copy_from_slice(&v.to_le_bytes());
        };
        for (b, (x, y)) in [
            (1, (1e-310, 1.5)),
            (1, (-3e-315, 2.0)),
            (2, (1e-310, 1.5)),
            (2, (1.25, 1e-312)),
            (4, (1.1 * 2f64.powi(-500), 1.3 * 2f64.powi(-500))),
            (4, (1.7 * 2f64.powi(-470), 1.9 * 2f64.powi(-480))),
            (0, (1e-200, 1e-200)),
        ] {
            let code = asm(&format!("fldcw 0x3f0(B); {}", ZONE_BODIES[b]), false);
            let mut d = data(&mut rng, 0x27f, 0);
            tiny(&mut d, 0x40, x);
            tiny(&mut d, 0x48, y);
            d[0x300..0x304].copy_from_slice(&1e-20f32.to_le_bytes());
            for mxcsr in [0x9fc0u64, 0x9fe0, 0x1f80] {
                let off = run(false, &code, &d, mxcsr, Mode::Jit, base);
                let st = run(false, &code, &d, mxcsr, Mode::Jit, cfg);
                agree(
                    &format!("zone body {b} {x:e} {y:e} mxcsr {mxcsr:#x} [{name}]"),
                    &off,
                    &st,
                    true,
                );
            }
        }
        // (ZONE_MARGIN's region: m64 products near 2^-1000 and 2^-984, normal and rounded up,
        // whose FMA residuals are denormals FPCR.FZ would flush to a zero: C1 of the product
        // left in ST(0) reads the residual, 1 per-op and 0 from a flushed one)
        let up = |v: f64, n: u64| f64::from_bits(v.to_bits() + n);
        for (x, y) in [
            (1.1 * 2f64.powi(-500), up(1.3 * 2f64.powi(-500), 5)),
            (-1.7 * 2f64.powi(-490), 1.9 * 2f64.powi(-495)),
        ] {
            // (a planned run of m64 operands whose last arithmetic is the product; no m32 store,
            // whose normal-float bound would cap the certified window at 2^-63)
            let code = asm(
                "fldcw 0x3f0(B); fld1; fdivl 0xe0(B); fstp %st(0); movss 0x300(B), %xmm0; \
                 fldl 0x50(B); fmull 0x58(B); fstpl 0x210(B); fldl 0x60(B); faddl 0x68(B); \
                 fstpl 0x218(B); fldl 0x40(B); fmull 0x48(B); nop",
                false,
            );
            let mut d = data(&mut rng, 0x27f, 0);
            for (at, v) in [
                (0x40, x),
                (0x48, y),
                (0x50, 1.5),
                (0x58, 2.25),
                (0x60, 3.0),
                (0x68, 0.5),
            ] {
                tiny(&mut d, at, v);
            }
            for mxcsr in [0x9fc0u64, 0x1f80] {
                let z0 = zone_counters();
                let off = run(false, &code, &d, mxcsr, Mode::Jit, base);
                let st = run(false, &code, &d, mxcsr, Mode::Jit, cfg);
                let z = zone_counters();
                println!(
                    "margin {x:e} {y:e} {mxcsr:#x} [{name}]: zone-free runs {} entries {}",
                    z[0] - z0[0],
                    z[1] - z0[1]
                );
                agree(
                    &format!("margin {x:e} {y:e} mxcsr {mxcsr:#x} [{name}]"),
                    &off,
                    &st,
                    true,
                );
                if z[0] == z0[0] {
                    bad.push(format!(
                        "margin {x:e} {y:e} {mxcsr:#x} [{name}]: no zone-free run"
                    ));
                }
            }
        }
    }
    assert!(bad.is_empty(), "entry check: {bad:#?}");
}

/// `Config::x87_neon_zone` under `Config::afp`: AFP puts
/// FPCR.AH into the guest's FPCR, under which the guard's FMAX returns its second operand for a
/// NaN, so `zone_free` refuses. The certified body that runs zone-free without AFP (x87_t1 and
/// with Config::fp_exceptions off) runs no zone-free run with it.
#[test]
fn x87_neon_zone_refuses_afp() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let t1 = Config::default().with_levers("x87_t1").unwrap();
    let plain = "fld1; fdivl 0xe0(B); fstp %st(0); movss 0x300(B), %xmm0; flds 0(B); \
                 fmuls 4(B); fadds 8(B); fstps 0x200(B); fldl 0x40(B); fmull 0x48(B); \
                 fstpl 0x208(B); nop";
    let mut rng = Rng(0x0988_e390);
    for &bits32 in testkit::guest_widths() {
        let code = asm(&format!("fldcw 0x3f0(B); {plain}"), bits32);
        let d = data(&mut rng, 0x27f, 0);
        for (name, base) in [
            ("x87_t1", t1),
            (
                "fpx_off",
                Config {
                    fp_exceptions: vmmate_x86::fpx::Switch::Off,
                    ..t1
                },
            ),
        ] {
            let cfg = on(
                Config {
                    x87_range: true,
                    ..base
                },
                true,
            );
            let mut runs = [0u64; 2];
            for (k, afp) in [false, true].into_iter().enumerate() {
                let z0 = zone_counters();
                run(bits32, &code, &d, 0x1f80, Mode::Jit, Config { afp, ..cfg });
                runs[k] = zone_counters()[0] - z0[0];
            }
            println!(
                "afp [{name}] bits32 {bits32}: zone-free runs without AFP {}, with {}",
                runs[0], runs[1]
            );
            assert!(
                runs[0] > 0,
                "[{name}] bits32 {bits32}: no zone-free run without AFP"
            );
            assert_eq!(
                runs[1], 0,
                "[{name}] bits32 {bits32}: a zone-free run under Config::afp"
            );
        }
    }
}

/// The calculations at every precision and in every rounding mode, with ordinary and with special
/// values: the interpreter, the per-op code and the runs agree.
fn calculations(bits32: bool) {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let c0 = counters();
    let mut rng = Rng(0x0ca1_c000 + bits32 as u64);
    for (b, body) in BODIES[..CALCS].iter().enumerate() {
        for pc in [0u16, 2, 3] {
            for rc in 0..4u16 {
                let cw = 0x7f | pc << 8 | rc << 10;
                for special in [0, 2] {
                    let d = data(&mut rng, cw, special);
                    let mxcsr = [0x1f80u64, 0x1fa0][rng.below(2) as usize];
                    check(
                        bits32,
                        true,
                        &format!("fldcw 0x3f0(B); {}{body}", PREFIXES[(rc & 1) as usize]),
                        &d,
                        mxcsr,
                        &format!("calculation {b} cw {cw:#x} mxcsr {mxcsr:#x} special {special}"),
                    );
                }
            }
        }
    }
    assert!(counters()[0] > c0[0], "no static run translated");
}

#[test]
fn calculations_agree_in_every_mode_x64() {
    calculations(false);
}

#[test]
fn calculations_agree_in_every_mode_i386() {
    if testkit::skip_i386() {
        return;
    }
    calculations(true);
}

// ---- code size ----

/// The host words that run when nothing special happens: from the block's first word, through
/// every unconditional branch, past every conditional one, to the first word that leaves the
/// block or was counted already. The code for special operands and the rollbacks lies behind
/// conditional branches. A run's guard is in the count, its per-op copy is not. A few words the
/// per-op code jumps over (rounding a store) are counted as well.
fn normal_path(words: &[u32]) -> usize {
    let mut seen = vec![false; words.len()];
    let mut at = 0isize;
    while let Some(&w) = usize::try_from(at).ok().and_then(|i| words.get(i)) {
        if std::mem::replace(&mut seen[at as usize], true) {
            break;
        }
        let b = w & 0xfc00_0000 == 0x1400_0000;
        let b_al = w & 0xff00_001f == 0x5400_000e;
        let br_or_ret = w & 0xff9f_fc1f == 0xd61f_0000;
        at += match w {
            _ if b => ((w << 6) as i32 >> 6) as isize,
            _ if b_al => ((w << 8) as i32 >> 13) as isize,
            _ if br_or_ret => break,
            _ => 1,
        };
    }
    seen.iter().filter(|s| **s).count()
}

/// The size tests' translator: the double runs and nothing that builds on them.
fn plain(bits32: bool) -> Config {
    Config {
        bits32,
        x87_f64: true,
        ..Config::default().with_levers("x87_t1").unwrap()
    }
}

/// [`normal_path`] of `body` translated as one block. Hold the test lock.
fn size(body: &str, cfg: Config) -> usize {
    let code = asm(body, cfg.bits32);
    let w = testkit::window();
    // SAFETY: the window's code region, under the lock.
    unsafe {
        let c = std::slice::from_raw_parts_mut(w.code as *mut u8, code.len() + 16);
        c.fill(0xcc);
        c[..code.len()].copy_from_slice(&code);
    }
    let mut j = jit::Jit::new(cfg);
    assert!(jit::compile_now(&mut j, w.code), "{body}: translates");
    let (_, words) = jit::test_block_host(&j, w.code).expect("the block");
    if std::env::var_os("X87_STATIC_DUMP").is_some() {
        for w in &words {
            eprintln!("DUMP .long {w:#010x}");
        }
        eprintln!("DUMP end {} of {}", normal_path(&words), words.len());
    }
    normal_path(&words)
}

/// Loads and stores in turn, as when a record's fields are converted to other types: only
/// `Config::x87_static` keeps such a block in one run.
#[test]
fn stores_between_loads_take_fewer_words() {
    let _g = testkit::lock();
    let body = "flds 0(B); fstpl 0x200(B); fildl 0xc0(B); fstps 0x208(B); fldl 0x40(B); \
                fstpl 0x210(B); flds 4(B); fstps 0x218(B); mov %eax, %edx";
    for (bits32, recorded) in [(true, 94), (false, 91)] {
        let off = plain(bits32);
        let r0 = counters()[0];
        let before = size(body, off);
        assert_eq!(counters()[0], r0, "a static run without the switch");
        let now = size(
            body,
            Config {
                x87_static: true,
                ..off
            },
        );
        assert_eq!(counters()[0], r0 + 1, "one run holds the whole block");
        assert!(now < before, "bits32 {bits32}: {before} -> {now} words");
        within(
            &format!("stores between loads, bits32 {bits32} (without: {before})"),
            now,
            recorded,
        );
    }
}

/// 21 readings scaled one by one, 63 x87 instructions of the 64 a block holds. A run without
/// `x87_static_arith` ends at the store before the next multiplication, so each reading is a run
/// of its own; with it they are one run.
#[test]
fn long_blocks_take_no_more_words() {
    let _g = testkit::lock();
    let body = (0..21)
        .map(|k| {
            format!(
                "flds {}(B); fmuls 0xf0(B); fstps {:#x}(B); ",
                4 * k,
                0x200 + 4 * k
            )
        })
        .collect::<String>()
        + "mov %eax, %edx";
    let off = plain(true);
    let mut before = usize::MAX;
    for (name, x87_static, x87_static_arith, runs, recorded) in [
        ("off", false, false, 0, 2894),
        ("x87_static", true, false, 21, 1273),
        ("x87_static_arith", true, true, 1, 613),
    ] {
        let r0 = counters()[0];
        let now = size(
            &body,
            Config {
                x87_static,
                x87_static_arith,
                ..off
            },
        );
        assert_eq!(counters()[0] - r0, runs, "{name}: runs");
        assert!(now <= before, "{name}: {before} -> {now} words");
        within(&format!("long block, {name}"), now, recorded);
        before = now;
    }
}

/// A polynomial with a counter, an address and a sum of integers worked out between its steps.
#[test]
fn integers_between_operations_take_fewer_words() {
    let _g = testkit::lock();
    let body = "flds 0(B); mov 0xc0(B), %eax; fmuls 4(B); add $3, %eax; fadds 8(B); \
                lea 4(%PB,%PA,4), C; fmuls 4(B); mov %eax, 0x204(B); fadds 12(B); \
                xor %eax, %edx; fstps 0x200(B); mov %edx, 0x208(B); nop";
    let off = Config {
        x87_static: true,
        x87_static_arith: true,
        ..plain(true)
    };
    let g1 = || {
        [
            jit::X87_G1_RUNS.load(Relaxed),
            jit::X87_G1_RETRIES.load(Relaxed),
        ]
    };
    let g0 = g1();
    let before = size(body, off);
    assert_eq!(g1(), g0, "a run with integers without the switch");
    let now = size(
        body,
        Config {
            x87_g1: true,
            ..off
        },
    );
    assert_eq!(g1(), [g0[0] + 1, g0[1]], "one run, not translated again");
    assert!(now < before, "{before} -> {now} words");
    within(
        &format!("integers between operations (without: {before})"),
        now,
        206,
    );
}

/// A scaled reading compared with a lower and an upper limit, both answers kept as status words.
#[test]
fn comparisons_read_by_fnstsw_take_fewer_words() {
    let _g = testkit::lock();
    let body = "flds 0(B); fmuls 4(B); fadds 8(B); fcoms 12(B); fnstsw %ax; mov %eax, %edx; \
                fcoms 16(B); fnstsw %ax; or %eax, %edx; fmuls 20(B); fstps 0x200(B); \
                mov %edx, 0x204(B); nop";
    let off = Config {
        x87_static: true,
        x87_static_arith: true,
        x87_g1: true,
        ..plain(true)
    };
    let n0 = neon_counters();
    let before = size(body, off);
    assert_eq!(
        neon_counters()[1],
        n0[1],
        "FNSTSW in a run without the switch"
    );
    let now = size(
        body,
        Config {
            x87_neon: true,
            ..off
        },
    );
    let n = neon_counters();
    assert_eq!(n[1], n0[1] + 2, "both FNSTSWs are in the run");
    assert_eq!((n[2], n[4]), (n0[2], n0[4]), "translated again");
    assert!(now < before, "{before} -> {now} words");
    within(
        &format!("comparisons read by FNSTSW (without: {before})"),
        now,
        158,
    );
}

/// Blocks that change between x87 and SSE arithmetic: x87 first, SSE first, and x87 on both
/// sides.
#[test]
fn changes_between_x87_and_sse_take_fewer_words() {
    let _g = testkit::lock();
    let off = Config {
        x87_range: true,
        x87_static: true,
        x87_static_arith: true,
        x87_g1: true,
        x87_neon: true,
        ..plain(true)
    };
    let z0 = zone_counters();
    let (mut before, mut now) = (0, 0);
    for (name, body) in [
        (
            "x87 first",
            "flds 0(B); fmuls 4(B); fadds 8(B); fstps 0x200(B); movss 12(B), %xmm0; \
             mulss 16(B), %xmm0; movss %xmm0, 0x204(B)",
        ),
        (
            "SSE first",
            "movss 12(B), %xmm1; addss 16(B), %xmm1; movss %xmm1, 0x204(B); fldl 0x40(B); \
             fmull 0x48(B); faddl 0x50(B); fstpl 0x208(B); mov %eax, %edx",
        ),
        (
            "x87 on both sides",
            "flds 0(B); fmuls 4(B); fmuls 8(B); fstps 0x200(B); movups 0x10(B), %xmm2; \
             mulps %xmm2, %xmm2; movups %xmm2, 0x210(B); fldl 0x40(B); faddl 0x48(B); \
             fmull 0x50(B); fstpl 0x208(B); mov %eax, %edx",
        ),
    ] {
        let a = size(body, off);
        let b = size(
            body,
            Config {
                x87_neon_zone: true,
                ..off
            },
        );
        eprintln!("changes between x87 and SSE, {name}: {a} -> {b} words");
        assert!(b <= a, "{name}: {a} -> {b} words");
        before += a;
        now += b;
    }
    let z = zone_counters();
    assert_eq!(
        z[0],
        z0[0] + 4,
        "each of the four runs keeps the guest's mode"
    );
    assert_eq!((z[3], z[4]), (z0[3], z0[4]), "translated again");
    assert!(now < before, "{before} -> {now} words");
    within(
        &format!("changes between x87 and SSE (without: {before})"),
        now,
        352,
    );
}

/// `now` words against the `recorded` number for this translator: 5 % more is a failure.
fn within(what: &str, now: usize, recorded: usize) {
    eprintln!("{what}: {now} words (recorded {recorded})");
    assert!(
        now * 100 <= recorded * 105,
        "{what}: {now} words, more than 5 % over the recorded {recorded}"
    );
}

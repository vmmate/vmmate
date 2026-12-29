//! The cases and lever sets tests/callinl.rs and tests/callinl_words.rs share.

use vmmate_x86::testkit;

/// The lever sets each case runs under (the engine's among them), each with the switch off
/// and on.
pub const LEVERS: [&str; 6] = [
    "",
    "call_cont",
    "call_cont,call_next,dispatch2",
    "every,ic,fault_flags,x87_t1",
    "every,ic,fault_flags,x87_t1,dispatch2,avxq",
    "every,ic,fault_flags,statemap,flags2,ywb,avxq",
];

/// `src` with the register names of the bitness (SP AX CX DX SI DI BX; W: the word size).
pub fn regs(src: &str, bits32: bool) -> String {
    let p = if bits32 { "%e" } else { "%r" };
    let mut s = src.to_string();
    for r in ["SP", "AX", "CX", "DX", "SI", "DI", "BX"] {
        s = s.replace(r, &format!("{p}{}", r.to_lowercase()));
    }
    s.replace('W', if bits32 { "4" } else { "8" })
}

/// `body`, then a jump past `funcs` to the code's last instruction.
pub fn code(body: &str, funcs: &str, bits32: bool) -> Vec<u8> {
    let src = regs(&format!("{body}; jmp 99f; {funcs}; 99: nop"), bits32);
    let pre = if bits32 { ".code32\n" } else { "" };
    testkit::assemble(&format!("{pre}_p:\n{}\n_e:\n", src.replace("; ", "\n")))
        .unwrap_or_else(|e| panic!("assemble {src}: {e}"))
        .func("p")
        .to_vec()
}

/// (name, body, funcs, inlined): `inlined` says whether a call site of the case is a leaf the
/// switch inlines.
pub const CASES: &[(&str, &str, &str, bool)] = &[
    // (a) a leaf in a loop
    (
        "leaf",
        "mov $100,%ecx; 1: call Lf; add %eax,%edx; dec %ecx; jnz 1b",
        "Lf: lea 3(AX),AX; ret",
        true,
    ),
    // (b) RET imm16 (stdcall's `ret 4` on i386), and one at or above 256 bytes
    (
        "ret imm16",
        "push $7; call Lg; add AX,DX",
        "Lg: mov W(SP),AX; ret $W",
        true,
    ),
    (
        "ret imm16 >= 256",
        "sub $0x200,SP; call Lh; add AX,DX",
        "Lh: mov $5,AX; ret $0x200",
        true,
    ),
    // (c) a callee that rewrites its return address: the guard misses, the RET goes there
    (
        "rewritten return",
        "call Lm; 2: inc DX; jmp 99f; 8: add $100,DX",
        "Lm: mov (SP),AX; add $(8b-2b),AX; mov AX,(SP); ret",
        true,
    ),
    // ... and one that pops it and pushes it back (the guard hits)
    (
        "pop push",
        "call Lq; inc DX",
        "Lq: pop AX; push AX; ret",
        true,
    ),
    // (d) a callee that pops its return address and jumps there: not a leaf
    ("pop jmp", "call Lp; inc DX", "Lp: pop AX; jmp *AX", false),
    // (e) the same callee twice in a block (the second call is a call), and a recursion
    (
        "twice",
        "call Lf; call Lf; add AX,DX",
        "Lf: lea 3(AX),AX; ret",
        true,
    ),
    (
        "recursion",
        "mov $5,%esi; call Lr; add AX,DX",
        "Lr: inc AX; dec %esi; jz 3f; call Lr; 3: ret",
        false,
    ),
    // (g) flags set in the callee and read after its return, and the caller's read in it
    (
        "flags out",
        "mov $3,DX; call Lc; setb %al; adc $0,DX; jbe 4f; inc DX; 4: nop",
        "Lc: cmp $5,DX; ret",
        true,
    ),
    (
        "flags in",
        "cmp $1,DX; call Ld; setc %cl; sbb $0,DX",
        "Ld: adc $0,SI; setbe %al; ret",
        true,
    ),
    // memory written in the callee, the pointer advanced
    (
        "store",
        "mov $9,AX; call Ls; call Ls; mov -W(BX),SI",
        "Ls: mov AX,(BX); add $W,BX; inc AX; ret",
        true,
    ),
    // (l) an x87 zone open at the call, with the guard missing and hitting
    (
        "x87 miss",
        "fld1; fld1; faddp; call Lm2; 2: jmp 99f; 8: fstpl (BX); movsd (BX),%xmm0; addsd %xmm0,%xmm0; cvtsd2si %xmm0,%eax",
        "Lm2: mov (SP),AX; add $(8b-2b),AX; mov AX,(SP); ret",
        true,
    ),
    (
        "x87 hit",
        "fld1; fldpi; fmulp; call Lf; fstpl 8(BX); mulsd 8(BX),%xmm2",
        "Lf: lea 3(AX),AX; ret",
        true,
    ),
    // (m) dirty YMM upper halves across the call
    (
        "ymm",
        "vmovups (BX),%ymm0; vaddps %ymm0,%ymm0,%ymm1; call Ly; vmovups %ymm1,0x40(BX); vzeroupper",
        "Ly: vaddps %ymm1,%ymm1,%ymm1; vmulps %ymm0,%ymm1,%ymm3; ret",
        true,
    ),
    // (u) a deferred NaN-check run across the call
    (
        "nan defer",
        "addps %xmm1,%xmm0; mulps %xmm2,%xmm0; call Ln; addps %xmm2,%xmm0; mulps %xmm1,%xmm3",
        "Ln: mulps %xmm1,%xmm0; addps %xmm0,%xmm3; ret",
        true,
    ),
    // (p) the code after the call falls into the callee (the block stops at code it holds)
    (
        "fall into",
        "call Lw; add AX,DX",
        "Lw: call Lf2; mov DX,SI; Lf2: add $1,DX; ret",
        true,
    ),
];

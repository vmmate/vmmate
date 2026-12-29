//! Where Rosetta 2 deviates from x86 hardware, x86's result as golden data:
//! every other oracle test compares against Rosetta, so these instructions need a
//! reference of their own.
//!
//! Each case pairs the deviating snippet with an equivalent sequence of instructions that
//! Rosetta executes correctly (CMP, MOV, branches, SUBSD/ADDPD ...), written from the SDM's
//! definition of the instruction. Rosetta runs the equivalent; that result is x86's, and is
//! recorded in `tests/golden/deviations.txt` tagged `x86-<deviation>`. The emulator runs the
//! deviating snippet in every mode and must match it. The live run also reports how many cases
//! Rosetta itself still gets wrong (it is not an error when Rosetta is fixed).
//!
//! Deviations covered:
//! - `cmpxchg-flags`: CMPXCHG sets CF/SF/OF/AF/PF from DEST - accumulator (x86: accumulator -
//!   DEST, as CMP).
//! - `cmpxchg-rax`: a successful 32-bit CMPXCHG zero-extends RAX (x86: RAX is not written).
//! - `mul-cmpxchg`: CMPXCHG on EAX/EDX right after a one-operand MUL sees a stale value.
//! - `split-lock-cmpxchgw`: a LOCK CMPXCHGW whose operand crosses a cache line loses the
//!   store in a loop.
//! - `hsub-nan`: HSUBPD and the subtracting lane of ADDSUBPD flip the sign of a NaN taken from
//!   the second operand (x86 never changes a NaN's sign there).
//! - `vpsxlvq-count`: VPSRLVQ/VPSLLVQ shift by a qword count's low dword (0x1_0000_0003 shifts
//!   by 3; x86 gives 0 for any count above 63; emu-5, x86-emulator.md 10.34). XMM register
//!   forms, and (emu-6, 10.35) every lane of the ymm forms, register and memory counts.
//! - `ptest-flags`: PTEST/VPTEST leave AF, PF, SF and OF as they were (x86 clears them); with
//!   all-ones operands and the ymm memory form too (emu-6); VTESTPS/PD xmm, ymm and m256 alike
//!   (emu-7).

use vmmate_x86::Mode;
use vmmate_x86::jit::{Config, Tso};
use vmmate_x86::state::fl;
use vmmate_x86::testkit::{self, Case, GoldenOracle, Rng};

const C: u64 = fl::CF;
const O: u64 = fl::OF;
const ALL: u64 = fl::ARITH;

/// (tag, name, deviating snippet, x86-equivalent snippet, defined flags, XMM registers only
/// the equivalent uses as scratch, seeds' operand kind)
struct Dev {
    tag: &'static str,
    name: &'static str,
    dev: &'static str,
    x86: &'static str,
    mask: u64,
    scratch_xmm: &'static [usize],
    kind: Kind,
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    /// EAX equals the memory/register operand in half the seeds
    Cmpxchg,
    /// XMM0/XMM1 hold special doubles (NaNs of both signs, infinities, zeros, normals)
    Doubles,
    /// XMM1's qwords are shift counts: a low dword below 70, a high dword zero, one or random
    Counts,
    /// XMM1/XMM2 for PTEST: random, XMM2 covering XMM1 (CF), disjoint from it (ZF), or zero;
    /// all-ones in the last seeds
    Ptest,
    /// Four qword shift counts at RBX (a low dword below 70, a high dword zero, one, the top
    /// bit or random), the values at RBX + 32
    MemCounts,
    /// The first VPTEST operand at RBX, the second at RBX + 32 (32 bytes each): random, all-ones,
    /// zero, covering, disjoint
    PtestMem,
    Plain,
}

const DEVS: &[Dev] = &[
    Dev {
        tag: "cmpxchg-flags",
        name: "cmpxchg_m32",
        dev: "lock cmpxchgl %ecx,(%rbx)",
        x86: "cmpl (%rbx),%eax; jne 1f; movl %ecx,(%rbx); jmp 2f; 1: movl (%rbx),%eax; 2:",
        mask: ALL,
        scratch_xmm: &[],
        kind: Kind::Cmpxchg,
    },
    Dev {
        tag: "cmpxchg-flags",
        name: "cmpxchg_m64",
        dev: "cmpxchgq %rcx,(%rbx)",
        x86: "cmpq (%rbx),%rax; jne 1f; movq %rcx,(%rbx); jmp 2f; 1: movq (%rbx),%rax; 2:",
        mask: ALL,
        scratch_xmm: &[],
        kind: Kind::Cmpxchg,
    },
    Dev {
        tag: "cmpxchg-flags",
        name: "cmpxchg_m16",
        dev: "lock cmpxchgw %cx,(%rbx)",
        x86: "cmpw (%rbx),%ax; jne 1f; movw %cx,(%rbx); jmp 2f; 1: movw (%rbx),%ax; 2:",
        mask: ALL,
        scratch_xmm: &[],
        kind: Kind::Cmpxchg,
    },
    Dev {
        tag: "cmpxchg-flags",
        name: "cmpxchg_m8",
        dev: "cmpxchgb %cl,(%rbx)",
        x86: "cmpb (%rbx),%al; jne 1f; movb %cl,(%rbx); jmp 2f; 1: movb (%rbx),%al; 2:",
        mask: ALL,
        scratch_xmm: &[],
        kind: Kind::Cmpxchg,
    },
    Dev {
        tag: "cmpxchg-rax",
        name: "cmpxchg_r32",
        // the destination register is always written (zero-extended), RAX only on failure
        dev: "cmpxchgl %ecx,%edx",
        x86: "cmpl %edx,%eax; jne 1f; movl %ecx,%edx; jmp 2f; 1: movl %edx,%edx; movl %edx,%eax; \
             2:",
        mask: ALL,
        scratch_xmm: &[],
        kind: Kind::Cmpxchg,
    },
    Dev {
        tag: "mul-cmpxchg",
        name: "mul_cmpxchg",
        dev: "mulq %r9; cmpxchgl %ecx,%edx; imul %r11d",
        x86: "mulq %r9; cmpl %edx,%eax; jne 1f; movl %ecx,%edx; jmp 2f; 1: movl %edx,%edx; \
             movl %edx,%eax; 2: imul %r11d",
        mask: C | O,
        scratch_xmm: &[],
        kind: Kind::Plain,
    },
    Dev {
        tag: "split-lock-cmpxchgw",
        name: "split_lock_cmpxchgw_63",
        // RBX is 1 MiB aligned: 63(%rbx) crosses a cache line. Each round reloads AX from memory, so
        // every CMPXCHG succeeds and the word ends 100 higher; Rosetta loses stores
        dev: "movl $100,%r8d; 1: movw 63(%rbx),%ax; movw %ax,%cx; incw %cx; \
             lock cmpxchgw %cx,63(%rbx); addl $1,%r9d; decl %r8d; jnz 1b",
        x86: "movl $100,%r8d; 1: movw 63(%rbx),%ax; movw %ax,%cx; incw %cx; cmpw 63(%rbx),%ax; \
             jne 2f; movw %cx,63(%rbx); 2: addl $1,%r9d; decl %r8d; jnz 1b",
        mask: ALL & !C,
        scratch_xmm: &[],
        kind: Kind::Plain,
    },
    Dev {
        tag: "split-lock-cmpxchgw",
        name: "split_lock_cmpxchgw_15",
        // RBX is 1 MiB aligned: 15(%rbx) crosses 16 bytes within a line. Each round reloads AX from memory, so
        // every CMPXCHG succeeds and the word ends 100 higher; Rosetta loses stores
        dev: "movl $100,%r8d; 1: movw 15(%rbx),%ax; movw %ax,%cx; incw %cx; \
             lock cmpxchgw %cx,15(%rbx); addl $1,%r9d; decl %r8d; jnz 1b",
        x86: "movl $100,%r8d; 1: movw 15(%rbx),%ax; movw %ax,%cx; incw %cx; cmpw 15(%rbx),%ax; \
             jne 2f; movw %cx,15(%rbx); 2: addl $1,%r9d; decl %r8d; jnz 1b",
        mask: ALL & !C,
        scratch_xmm: &[],
        kind: Kind::Plain,
    },
    Dev {
        tag: "hsub-nan",
        name: "hsubpd",
        dev: "hsubpd %xmm1,%xmm0",
        x86: "movapd %xmm0,%xmm2; unpckhpd %xmm2,%xmm2; subsd %xmm2,%xmm0; \
              movapd %xmm1,%xmm3; unpckhpd %xmm3,%xmm3; movapd %xmm1,%xmm4; subsd %xmm3,%xmm4; \
              unpcklpd %xmm4,%xmm0",
        mask: ALL,
        scratch_xmm: &[2, 3, 4],
        kind: Kind::Doubles,
    },
    Dev {
        tag: "hsub-nan",
        name: "addsubpd",
        dev: "addsubpd %xmm1,%xmm0",
        // scalar operations only: a discarded lane must not raise flags
        x86: "movapd %xmm0,%xmm2; subsd %xmm1,%xmm2; unpckhpd %xmm0,%xmm0; movapd %xmm1,%xmm3; \
              unpckhpd %xmm3,%xmm3; addsd %xmm3,%xmm0; unpcklpd %xmm0,%xmm2; movapd %xmm2,%xmm0",
        mask: ALL,
        scratch_xmm: &[2, 3],
        kind: Kind::Doubles,
    },
    Dev {
        tag: "vpsxlvq-count",
        name: "vpsrlvq",
        dev: "vpsrlvq %xmm1,%xmm2,%xmm0; vpextrq $1,%xmm1,%rcx; vmovq %xmm0,%rax; \
              vpextrq $1,%xmm0,%rdx",
        x86: "vmovq %xmm1,%rcx; vmovq %xmm2,%rax; cmp $64,%rcx; jb 1f; xor %eax,%eax; jmp 2f; \
              1: shr %cl,%rax; 2: vpextrq $1,%xmm1,%rcx; vpextrq $1,%xmm2,%rdx; cmp $64,%rcx; \
              jb 3f; xor %edx,%edx; jmp 4f; 3: shr %cl,%rdx; 4: vmovq %rax,%xmm0; \
              vpinsrq $1,%rdx,%xmm0,%xmm0",
        mask: 0,
        scratch_xmm: &[],
        kind: Kind::Counts,
    },
    Dev {
        tag: "vpsxlvq-count",
        name: "vpsllvq",
        dev: "vpsllvq %xmm1,%xmm2,%xmm0; vpextrq $1,%xmm1,%rcx; vmovq %xmm0,%rax; \
              vpextrq $1,%xmm0,%rdx",
        x86: "vmovq %xmm1,%rcx; vmovq %xmm2,%rax; cmp $64,%rcx; jb 1f; xor %eax,%eax; jmp 2f; \
              1: shl %cl,%rax; 2: vpextrq $1,%xmm1,%rcx; vpextrq $1,%xmm2,%rdx; cmp $64,%rcx; \
              jb 3f; xor %edx,%edx; jmp 4f; 3: shl %cl,%rdx; 4: vmovq %rax,%xmm0; \
              vpinsrq $1,%rdx,%xmm0,%xmm0",
        mask: 0,
        scratch_xmm: &[],
        kind: Kind::Counts,
    },
    // the same for the upper lanes of a ymm form and for memory counts (emu-6: counts from
    // 2^32 up in every lane, x86-emulator.md 10.35). Counts at RBX, values at RBX + 32; the
    // upper lanes are brought out through XMM3, RAX and RDX
    Dev {
        tag: "vpsxlvq-count",
        name: "vpsrlvq_ymm_m256",
        dev: "vmovdqu 32(%rbx),%ymm2; vpsrlvq (%rbx),%ymm2,%ymm0; vextracti128 $1,%ymm0,%xmm3; \
             vmovq %xmm3,%rax; vpextrq $1,%xmm3,%rdx; mov 24(%rbx),%rcx; vzeroupper",
        x86: "vmovdqu 32(%rbx),%xmm2; mov 0(%rbx),%rcx; mov 32(%rbx),%rax; cmp $64,%rcx; jb 1f; \
             xor %eax,%eax; jmp 2f; 1: shr %cl,%rax; 2: vmovq %rax,%xmm0; mov 8(%rbx),%rcx; \
             mov 40(%rbx),%rax; cmp $64,%rcx; jb 3f; xor %eax,%eax; jmp 4f; 3: shr %cl,%rax; \
             4: vpinsrq $1,%rax,%xmm0,%xmm0; mov 16(%rbx),%rcx; mov 48(%rbx),%rax; cmp $64,%rcx; \
             jb 5f; xor %eax,%eax; jmp 6f; 5: shr %cl,%rax; 6: vmovq %rax,%xmm3; mov 24(%rbx),%rcx; \
             mov 56(%rbx),%rdx; cmp $64,%rcx; jb 7f; xor %edx,%edx; jmp 8f; 7: shr %cl,%rdx; \
             8: vpinsrq $1,%rdx,%xmm3,%xmm3; vzeroupper",
        mask: 0,
        scratch_xmm: &[],
        kind: Kind::MemCounts,
    },
    Dev {
        tag: "vpsxlvq-count",
        name: "vpsllvq_ymm",
        dev: "vmovdqu (%rbx),%ymm1; vmovdqu 32(%rbx),%ymm2; vpsllvq %ymm1,%ymm2,%ymm0; \
             vextracti128 $1,%ymm0,%xmm3; vmovq %xmm3,%rax; vpextrq $1,%xmm3,%rdx; \
             mov 24(%rbx),%rcx; vzeroupper",
        x86: "vmovdqu (%rbx),%xmm1; vmovdqu 32(%rbx),%xmm2; mov 0(%rbx),%rcx; mov 32(%rbx),%rax; \
             cmp $64,%rcx; jb 1f; xor %eax,%eax; jmp 2f; 1: shl %cl,%rax; 2: vmovq %rax,%xmm0; \
             mov 8(%rbx),%rcx; mov 40(%rbx),%rax; cmp $64,%rcx; jb 3f; xor %eax,%eax; jmp 4f; \
             3: shl %cl,%rax; 4: vpinsrq $1,%rax,%xmm0,%xmm0; mov 16(%rbx),%rcx; mov 48(%rbx),%rax; \
             cmp $64,%rcx; jb 5f; xor %eax,%eax; jmp 6f; 5: shl %cl,%rax; 6: vmovq %rax,%xmm3; \
             mov 24(%rbx),%rcx; mov 56(%rbx),%rdx; cmp $64,%rcx; jb 7f; xor %edx,%edx; jmp 8f; \
             7: shl %cl,%rdx; 8: vpinsrq $1,%rdx,%xmm3,%xmm3; vzeroupper",
        mask: 0,
        scratch_xmm: &[],
        kind: Kind::MemCounts,
    },
    Dev {
        tag: "vpsxlvq-count",
        name: "vpsllvq_ymm_m256",
        dev: "vmovdqu 32(%rbx),%ymm2; vpsllvq (%rbx),%ymm2,%ymm0; vextracti128 $1,%ymm0,%xmm3; \
             vmovq %xmm3,%rax; vpextrq $1,%xmm3,%rdx; mov 24(%rbx),%rcx; vzeroupper",
        x86: "vmovdqu 32(%rbx),%xmm2; mov 0(%rbx),%rcx; mov 32(%rbx),%rax; cmp $64,%rcx; jb 1f; \
             xor %eax,%eax; jmp 2f; 1: shl %cl,%rax; 2: vmovq %rax,%xmm0; mov 8(%rbx),%rcx; \
             mov 40(%rbx),%rax; cmp $64,%rcx; jb 3f; xor %eax,%eax; jmp 4f; 3: shl %cl,%rax; \
             4: vpinsrq $1,%rax,%xmm0,%xmm0; mov 16(%rbx),%rcx; mov 48(%rbx),%rax; cmp $64,%rcx; \
             jb 5f; xor %eax,%eax; jmp 6f; 5: shl %cl,%rax; 6: vmovq %rax,%xmm3; mov 24(%rbx),%rcx; \
             mov 56(%rbx),%rdx; cmp $64,%rcx; jb 7f; xor %edx,%edx; jmp 8f; 7: shl %cl,%rdx; \
             8: vpinsrq $1,%rdx,%xmm3,%xmm3; vzeroupper",
        mask: 0,
        scratch_xmm: &[],
        kind: Kind::MemCounts,
    },
    Dev {
        tag: "vpsxlvq-count",
        name: "vpsrlvq_xmm_m128",
        dev: "vmovdqu 32(%rbx),%xmm2; vpsrlvq (%rbx),%xmm2,%xmm0; vmovq %xmm0,%rax; \
             vpextrq $1,%xmm0,%rdx; mov 8(%rbx),%rcx",
        x86: "vmovdqu 32(%rbx),%xmm2; mov 0(%rbx),%rcx; mov 32(%rbx),%rax; cmp $64,%rcx; jb 1f; \
             xor %eax,%eax; jmp 2f; 1: shr %cl,%rax; 2: vmovq %rax,%xmm0; mov 8(%rbx),%rcx; \
             mov 40(%rbx),%rdx; cmp $64,%rcx; jb 3f; xor %edx,%edx; jmp 4f; 3: shr %cl,%rdx; \
             4: vpinsrq $1,%rdx,%xmm0,%xmm0",
        mask: 0,
        scratch_xmm: &[],
        kind: Kind::MemCounts,
    },
    Dev {
        tag: "ptest-flags",
        name: "ptest",
        // the flags also reach the stack slot below RSP, as the equivalent's POPF leaves them
        dev: "ptest %xmm1,%xmm2; pushfq; popfq; mov $0,%eax; mov $0,%ecx; mov $0,%edx",
        x86: "vpand %xmm1,%xmm2,%xmm3; vpandn %xmm1,%xmm2,%xmm4; xor %edx,%edx; vmovq %xmm3,%rax; \
              vpextrq $1,%xmm3,%rcx; or %rcx,%rax; jnz 1f; or $0x40,%edx; 1: vmovq %xmm4,%rax; \
              vpextrq $1,%xmm4,%rcx; or %rcx,%rax; jnz 2f; or $1,%edx; 2: pushfq; \
              andq $-0x8d6,(%rsp); or %rdx,(%rsp); popfq; mov $0,%eax; mov $0,%ecx; mov $0,%edx",
        mask: ALL,
        scratch_xmm: &[3, 4],
        kind: Kind::Ptest,
    },
    // VPTEST ymm (the states' upper halves are zero: the same flags as the low halves')
    Dev {
        tag: "ptest-flags",
        name: "vptest",
        dev: "vptest %ymm1,%ymm2; pushfq; popfq; mov $0,%eax; mov $0,%ecx; mov $0,%edx",
        x86: "vpand %xmm1,%xmm2,%xmm3; vpandn %xmm1,%xmm2,%xmm4; xor %edx,%edx; vmovq %xmm3,%rax; \
              vpextrq $1,%xmm3,%rcx; or %rcx,%rax; jnz 1f; or $0x40,%edx; 1: vmovq %xmm4,%rax; \
              vpextrq $1,%xmm4,%rcx; or %rcx,%rax; jnz 2f; or $1,%edx; 2: pushfq; \
              andq $-0x8d6,(%rsp); or %rdx,(%rsp); popfq; mov $0,%eax; mov $0,%ecx; mov $0,%edx",
        mask: ALL,
        scratch_xmm: &[3, 4],
        kind: Kind::Ptest,
    },
    // VPTEST ymm, m256 with operands in memory (RBX: the first operand, RBX + 32: the second),
    // all-ones among them (emu-6)
    Dev {
        tag: "ptest-flags",
        name: "vptest_ymm_m256",
        dev: "vmovdqu (%rbx),%ymm1; vptest 32(%rbx),%ymm1; pushfq; popfq; vzeroupper; mov $0,%eax; \
              mov $0,%ecx; mov $0,%edx",
        x86: "vmovdqu (%rbx),%xmm1; xor %edx,%edx; mov (%rbx),%rax; and 32(%rbx),%rax; \
              mov 8(%rbx),%rcx; and 40(%rbx),%rcx; or %rcx,%rax; mov 16(%rbx),%rcx; \
              and 48(%rbx),%rcx; or %rcx,%rax; mov 24(%rbx),%rcx; and 56(%rbx),%rcx; or %rcx,%rax; \
              jnz 1f; or $0x40,%edx; 1: mov (%rbx),%rax; not %rax; and 32(%rbx),%rax; \
              mov 8(%rbx),%rcx; not %rcx; and 40(%rbx),%rcx; or %rcx,%rax; mov 16(%rbx),%rcx; \
              not %rcx; and 48(%rbx),%rcx; or %rcx,%rax; mov 24(%rbx),%rcx; not %rcx; \
              and 56(%rbx),%rcx; or %rcx,%rax; jnz 2f; or $1,%edx; 2: pushfq; \
              andq $-0x8d6,(%rsp); or %rdx,(%rsp); popfq; vzeroupper; mov $0,%eax; mov $0,%ecx; \
              mov $0,%edx",
        mask: ALL,
        scratch_xmm: &[],
        kind: Kind::PtestMem,
    },
    // VTESTPS/PD: the same flags over the lanes' sign bits, and the same deviation (emu-7)
    Dev {
        tag: "ptest-flags",
        name: "vtestps",
        dev: "vtestps %xmm1,%xmm2; pushfq; popfq; mov $0,%eax; mov $0,%ecx; mov $0,%edx",
        x86: "vandps %xmm1,%xmm2,%xmm3; vandnps %xmm1,%xmm2,%xmm4; xor %edx,%edx; \
              vmovmskps %xmm3,%eax; test %eax,%eax; jnz 1f; or $0x40,%edx; 1: vmovmskps %xmm4,%eax; \
              test %eax,%eax; jnz 2f; or $1,%edx; 2: pushfq; andq $-0x8d6,(%rsp); or %rdx,(%rsp); \
              popfq; mov $0,%eax; mov $0,%ecx; mov $0,%edx",
        mask: ALL,
        scratch_xmm: &[3, 4],
        kind: Kind::Ptest,
    },
    Dev {
        tag: "ptest-flags",
        name: "vtestpd",
        dev: "vtestpd %xmm1,%xmm2; pushfq; popfq; mov $0,%eax; mov $0,%ecx; mov $0,%edx",
        x86: "vandpd %xmm1,%xmm2,%xmm3; vandnpd %xmm1,%xmm2,%xmm4; xor %edx,%edx; \
              vmovmskpd %xmm3,%eax; test %eax,%eax; jnz 1f; or $0x40,%edx; 1: vmovmskpd %xmm4,%eax; \
              test %eax,%eax; jnz 2f; or $1,%edx; 2: pushfq; andq $-0x8d6,(%rsp); or %rdx,(%rsp); \
              popfq; mov $0,%eax; mov $0,%ecx; mov $0,%edx",
        mask: ALL,
        scratch_xmm: &[3, 4],
        kind: Kind::Ptest,
    },
    // VTESTPS ymm (upper halves zero: the low halves' flags)
    Dev {
        tag: "ptest-flags",
        name: "vtestps_ymm",
        dev: "vtestps %ymm1,%ymm2; pushfq; popfq; mov $0,%eax; mov $0,%ecx; mov $0,%edx",
        x86: "vandps %xmm1,%xmm2,%xmm3; vandnps %xmm1,%xmm2,%xmm4; xor %edx,%edx; \
              vmovmskps %xmm3,%eax; test %eax,%eax; jnz 1f; or $0x40,%edx; 1: vmovmskps %xmm4,%eax; \
              test %eax,%eax; jnz 2f; or $1,%edx; 2: pushfq; andq $-0x8d6,(%rsp); or %rdx,(%rsp); \
              popfq; mov $0,%eax; mov $0,%ecx; mov $0,%edx",
        mask: ALL,
        scratch_xmm: &[3, 4],
        kind: Kind::Ptest,
    },
    // VTESTPD ymm, m256 (RBX: the first operand, RBX + 32: the second)
    Dev {
        tag: "ptest-flags",
        name: "vtestpd_ymm_m256",
        dev: "vmovdqu (%rbx),%ymm1; vtestpd 32(%rbx),%ymm1; pushfq; popfq; vzeroupper; mov $0,%eax; \
              mov $0,%ecx; mov $0,%edx",
        x86: "vmovdqu (%rbx),%ymm1; vmovdqu 32(%rbx),%ymm3; vandpd %ymm3,%ymm1,%ymm4; \
              vandnpd %ymm3,%ymm1,%ymm5; xor %edx,%edx; vmovmskpd %ymm4,%eax; test %eax,%eax; \
              jnz 1f; or $0x40,%edx; 1: vmovmskpd %ymm5,%eax; test %eax,%eax; jnz 2f; or $1,%edx; \
              2: pushfq; andq $-0x8d6,(%rsp); or %rdx,(%rsp); popfq; vzeroupper; \
              vpxor %xmm3,%xmm3,%xmm3; vpxor %xmm4,%xmm4,%xmm4; vpxor %xmm5,%xmm5,%xmm5; \
              mov $0,%eax; mov $0,%ecx; mov $0,%edx",
        mask: ALL,
        scratch_xmm: &[3, 4, 5],
        kind: Kind::PtestMem,
    },
];

fn special_f64(rng: &mut Rng) -> u64 {
    let sign = rng.below(2) << 63;
    let frac = rng.u64() & 0xf_ffff_ffff_ffff;
    sign | match rng.below(6) {
        0 | 1 => 0x7ff8_0000_0000_0000 | frac,        // QNaN
        2 => 0x7ff0_0000_0000_0000 | (frac >> 1) | 1, // SNaN
        3 => 0x7ff0_0000_0000_0000,                   // inf
        4 => 0,                                       // zero
        _ => 0x3ff0_0000_0000_0000 + (frac >> 4),     // ~1.x
    }
}

fn modes() -> [(&'static str, Mode, Config); 4] {
    [
        ("interp", Mode::Interp, Config::default()),
        ("jit", Mode::Jit, Config::default()),
        (
            "jit-tso-rcpc",
            Mode::Jit,
            Config {
                tso: Tso::Rcpc,
                ..Config::default()
            },
        ),
        (
            "jit-interp-only",
            Mode::Jit,
            Config {
                interp_only: true,
                ..Config::default()
            },
        ),
    ]
}

#[test]
fn rosetta_deviations_follow_x86() {
    let _g = testkit::lock();
    let Some(mut oracle) = GoldenOracle::start("deviations") else {
        return;
    };
    let src: String = DEVS
        .iter()
        .map(|d| {
            format!(
                ".globl _{0}\n_{0}:\n{1}\n.globl _{0}_x86\n_{0}_x86:\n{2}\n",
                d.name,
                d.dev.replace("; ", "\n"),
                d.x86.replace("; ", "\n")
            )
        })
        .chain(std::iter::once(".globl _zz_end\n_zz_end:\n".to_string()))
        .collect();
    let obj = testkit::assemble(&src).expect("assemble");
    let mut failures = Vec::new();
    // per deviation: (cases, cases Rosetta gets wrong)
    let mut tally = std::collections::BTreeMap::<&str, (u32, u32)>::new();
    for d in DEVS {
        let code = obj.func(d.name);
        let x86_code = obj.func(&format!("{}_x86", d.name));
        for seed in 1..=48u64 {
            let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ d.name.len() as u64);
            let mut data: Vec<u8> = (0..4096).map(|_| rng.u64() as u8).collect();
            let mut snap = testkit::random_snap(&mut rng, data.len() as u64);
            match d.kind {
                Kind::Cmpxchg if seed % 2 == 0 => {
                    // equal: the memory operand (RBX) or EDX takes the accumulator's value
                    let a = snap.gpr[0];
                    data[..8].copy_from_slice(&a.to_le_bytes());
                    snap.gpr[2] = (snap.gpr[2] & !0xffff_ffff) | (a & 0xffff_ffff);
                }
                Kind::Doubles => {
                    for r in 0..2 {
                        snap.xmm[r] = [special_f64(&mut rng), special_f64(&mut rng)];
                    }
                }
                Kind::Ptest => {
                    let x = [rng.u64(), rng.u64()];
                    let r = [rng.u64(), rng.u64()];
                    snap.xmm[1] = x;
                    snap.xmm[2] = match seed % 4 {
                        0 => r,
                        1 => [x[0] | r[0], x[1] | r[1]],
                        2 => [!x[0] & r[0], !x[1] & r[1]],
                        _ => [0, 0],
                    };
                    // all-ones (emu-6): both, either one with a random or zero other
                    const ONES: [u64; 2] = [u64::MAX; 2];
                    match seed {
                        43 => (snap.xmm[1], snap.xmm[2]) = (ONES, ONES),
                        44 => snap.xmm[1] = ONES,
                        45 => snap.xmm[2] = ONES,
                        46 => (snap.xmm[1], snap.xmm[2]) = (ONES, [0, 0]),
                        47 => (snap.xmm[1], snap.xmm[2]) = ([0, 0], ONES),
                        48 => (snap.xmm[1], snap.xmm[2]) = (ONES, [u64::MAX, u64::MAX >> 1]),
                        _ => {}
                    }
                }
                Kind::MemCounts => {
                    for k in 0..4 {
                        let hi = match rng.below(4) {
                            0 => 0,
                            1 => 1,
                            2 => 0x8000_0000,
                            _ => rng.u64() >> 32,
                        };
                        let q = hi << 32 | rng.below(70);
                        data[8 * k..8 * k + 8].copy_from_slice(&q.to_le_bytes());
                    }
                }
                Kind::PtestMem => {
                    let q = |data: &[u8], k: usize| {
                        u64::from_le_bytes(data[8 * k..8 * k + 8].try_into().unwrap())
                    };
                    let (a, b): ([u64; 4], [u64; 4]) = (
                        std::array::from_fn(|k| q(&data, k)),
                        std::array::from_fn(|k| q(&data, 4 + k)),
                    );
                    let (a, b) = match seed % 6 {
                        0 => (a, b),
                        1 => ([u64::MAX; 4], [u64::MAX; 4]),
                        2 => ([u64::MAX; 4], b),
                        3 => ([0; 4], [u64::MAX; 4]),
                        // the second operand inside the first (CF), or outside it (ZF)
                        4 => (a, std::array::from_fn(|k| a[k] & b[k])),
                        _ => (a, std::array::from_fn(|k| !a[k] & b[k])),
                    };
                    for k in 0..4 {
                        data[8 * k..8 * k + 8].copy_from_slice(&a[k].to_le_bytes());
                        data[32 + 8 * k..40 + 8 * k].copy_from_slice(&b[k].to_le_bytes());
                    }
                }
                Kind::Counts => {
                    for q in snap.xmm[1].iter_mut() {
                        let hi = match rng.below(3) {
                            0 => 0,
                            1 => 1,
                            _ => rng.u64() >> 32,
                        };
                        *q = hi << 32 | rng.below(70);
                    }
                }
                _ => {}
            }
            tally.entry(d.tag).or_default().0 += 1;
            let want = oracle.x86(d.tag, code, &data, &snap, |o| o.run(x86_code, &data, &snap));
            let Ok(want) = want else {
                failures.push(format!(
                    "{} seed {seed}: the x86 equivalent faulted",
                    d.name
                ));
                continue;
            };
            if let Some(o) = oracle.rosetta() {
                let mut r = o.run(code, &data, &snap);
                if let Ok(r) = &mut r {
                    for &x in d.scratch_xmm {
                        r.0.xmm[x] = want.0.xmm[x];
                    }
                }
                if !matches!(&r, Ok(r) if testkit::diff(&want, r, d.mask).is_empty()) {
                    tally.entry(d.tag).or_default().1 += 1;
                }
            }
            for (mname, mode, cfg) in modes() {
                let case = Case {
                    name: d.name,
                    code,
                    data: &data,
                    snap,
                    flag_mask: d.mask,
                };
                match testkit::run_emulated(&case, mode, cfg) {
                    Ok(mut got) => {
                        for &x in d.scratch_xmm {
                            got.0.xmm[x] = want.0.xmm[x];
                        }
                        let diff = testkit::diff(&want, &got, d.mask);
                        if !diff.is_empty() {
                            failures.push(format!(
                                "{} ({}) seed {seed} [{mname}]:\n{diff}",
                                d.name, d.tag
                            ));
                        }
                    }
                    Err(f) => {
                        failures.push(format!("{} seed {seed} [{mname}]: fault {f:?}", d.name))
                    }
                }
            }
        }
    }
    if oracle.rosetta().is_some() {
        for (tag, (n, wrong)) in &tally {
            eprintln!("{tag}: Rosetta differs from x86 in {wrong} of {n} cases");
        }
    }
    assert!(
        failures.is_empty(),
        "{} mismatches:\n{}",
        failures.len(),
        failures[..failures.len().min(12)].join("")
    );
}

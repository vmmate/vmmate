//! Control-transfer codegen levers (XC1, x86-emulator.md 10.47): kernels shaped like the hot
//! blocks of call-heavy programs (direct i386 runtime calls, x64 calls through
//! pointers): direct calls, call chains, vtable calls (one and two targets per site), switch
//! tables, the `call $+5; pop` PC thunk and a flag return. Each runs in the
//! interpreter and in the JIT under every lever combination and must end in the same state;
//! `cf_bench` (ignored) runs one kernel in a loop for qemu's TCG plugin counts
//! (`scripts/x86-linux-jit-tests.py --cf-bench`). The i386 tests run where the window below
//! 4 GiB can be mapped, on macOS in the signed runner; the x64 kernels run in the 64-bit window.

use std::sync::atomic::Ordering;
use vmmate_x86::Mode;
use vmmate_x86::jit::{self, Config, fault};
use vmmate_x86::testkit::{self, Case, Snap};

/// The levers, by name (`CF_BENCH_LEVERS`, comma-separated), applied to a default Config.
fn with_levers(names: &str) -> Config {
    Config::default()
        .with_levers(names)
        .unwrap_or_else(|| panic!("unknown lever in {names}"))
}

/// Every lever combination the equivalence tests run.
const COMBOS: &[&str] = &[
    "",
    "flags_calls",
    "call_cont",
    "call_next",
    "flags_calls,call_cont",
    "cf_incdec",
    "flags_calls,call_cont,call_next",
    "flags_calls,call_cont,call_next,cf_incdec",
    "ycache_loop",
    "flags_calls,call_cont,call_next,cf_incdec,ycache_loop",
    "nzcv_jcc",
    "flags_calls,call_cont,call_next,cf_incdec,nzcv_jcc",
    "zone_links",
    "flags_calls,call_cont,call_next,cf_incdec,zone_links",
    "zone_links,nzcv_jcc",
    "native_forms",
    // the x87 levers xtajit turns on, and the double runs beside them and alone
    "x87_t1",
    "x87_t1,x87_f64",
    "x87_f64",
    "flags_calls,call_cont,call_next,cf_incdec,native_forms",
    "every",
    // the inline caches (x86-emulator.md 10.48)
    "ic",
    "ic_calls",
    "ic_jumps",
    "ic,call_cont",
    "every,ic",
    // The x64 ABI rule (the old one) and its flags_calls arm, cf_bench's arms A and C
    "x64_flags_calls_off",
    "x64_flags_calls_off,flags_calls",
    // XPERF-DISPATCH (docs/designs/x86-dispatch2.md)
    "dispatch2",
    "every,ic,dispatch2",
    // XLAT-LINK (docs/designs/x86-xlink.md): CALLLIT and RINGFAULT over the engine's levers
    "every,ic,fault_flags,dispatch2,region,calllit,ringfault",
    // tier-1 local regions (docs/designs/x86-region-tier1.md), alone and with the levers the
    // engine turns on
    "region",
    "region,call_cont",
    "every,ic,region",
    // regions under the production flag records at fault sites (Config::fault_flags)
    "fault_flags,region",
    "every,ic,fault_flags,region",
    // XPERF-AVX (Config::avxq): alone, with the engine's on-by-default levers, with all
    "avxq",
    "avxq,ycache_loop,native_forms,nzcv_jcc,cf_incdec",
    "every,avxq",
    // The three XPERF blocks together, as a default flip would run them
    "region,avxq",
    "every,ic,fault_flags,dispatch2,region,avxq",
    // XPERF-D2PLACE (Config::align): loop heads, every block, and with the XPERF levers
    "align",
    "align_all",
    "every,ic,dispatch2,region,align",
    // OPT-X64 MADDKEEP (Config::maddubs_keep, kept only where SHUF1 lists the joins): alone,
    // with AVXQ and with the engine's levers
    "avxq,shuf1",
    "avxq,shuf1,maddkeep",
    "every,ic,fault_flags,dispatch2,avxq,shuf1,flagx,maddkeep",
    "every,ic,fault_flags,dispatch2,region,avxq,shuf1,maddkeep",
    // OPT-X64 REPCHUNK (Config::rep_chunk): alone and with the engine's levers
    "repchunk",
    "every,ic,fault_flags,dispatch2,region,avxq,shuf1,flagx,maddkeep,repchunk",
    // OPT-X64 MMXV (Config::mmxv): alone, with the MMX forms of AVXQ and with the engine's levers
    "mmxv",
    "mmx_lazy,avxq,mmxv",
    "mmx_lazy,avxq,mmxv,mmxwb",
    "mmx_lazy,mmxwarm",
    "mmx_lazy,avxq,mmxv,mmxwb,mmxwarm",
    "mmx_lazy,statemap,mmxv,mmxwb,mmxr",
    "every,ic,fault_flags,dispatch2,region,avxq,shuf1,flagx,maddkeep,repchunk,mmx_lazy,mmxv",
    // OPT-REPSTR REPBULK (Config::rep_bulk): alone and with the engine's levers
    "repbulk",
    "every,ic,fault_flags,dispatch2,region,avxq,shuf1,flagx,maddkeep,repchunk,repbulk",
    // OPT-NANACC2 (Config::nan_acc2): alone, with AVXQ's pool and with the engine's levers
    "nanacc2",
    "avxq,ycache_loop,nanacc2",
    "every,ic,fault_flags,dispatch2,region,avxq,shuf1,flagx,maddkeep,repchunk,repbulk,nanacc2",
];

/// Kernels of AVX2/MMX pixel-processing forms (XPERF-AVX): MMX forms that take the
/// interpreter helper without `Config::avxq` (and VPABSW without native_forms); no helper call
/// under avxq.
const AVXQ_KERNELS: &[&str] = &["satd", "sad", "madd"];

/// Kernels of forms that take the interpreter helper without `native_forms` (XC1 lever (c)):
/// they make no helper call only under it.
const FORMS_KERNELS: &[&str] = &["dpps", "ssse3", "cvt"];

/// The kernel's loop body and its out-of-loop functions (`1:` is the loop head, ECX/RCX the
/// count, EDX/RDX the accumulator; the prologue fills the tables at EBX/RBX).
fn kernel(name: &str, bits32: bool) -> (&'static str, &'static str) {
    if let Some(k) = region_kernel(name, bits32) {
        return (k, "");
    }
    if bits32 {
        match name {
            // OPT-X64 REPCHUNK (Config::rep_chunk) in i386 code: the x64 kernel's cases
            "repmov" => (
                "push %ecx; mov %ecx,%eax; and $63,%eax; cld; lea 0x400(%ebx),%esi; \
                 lea 0x700(%ebx),%edi; lea 70(%eax),%ecx; rep movsb; lea 0x700(%ebx),%esi; \
                 lea 0x709(%ebx),%edi; lea 80(%eax),%ecx; rep movsb; lea 0x720(%ebx),%esi; \
                 lea 0x710(%ebx),%edi; mov $40,%ecx; rep movsw; mov %edx,%eax; \
                 lea 0x800(%ebx),%edi; mov $37,%ecx; rep stosl; lea 0x940(%ebx),%edi; \
                 mov $131,%ecx; rep stosb; lea 0x9c8(%ebx),%edi; mov $33,%ecx; rep stosw; \
                 lea 0xa60(%ebx),%esi; lea 0xb00(%ebx),%edi; mov $50,%ecx; rep movsl; \
                 lea 0xb00(%ebx),%esi; lea 0xb41(%ebx),%edi; mov $150,%ecx; rep movsb; \
                 lea 0xb42(%ebx),%esi; lea 0xb02(%ebx),%edi; mov $150,%ecx; rep movsb; pop %ecx; \
                 movzbl 0x713(%ebx),%eax; add %eax,%edx; movzbl 0xb9f(%ebx),%eax; \
                 add %eax,%edx; inc %edx",
                "",
            ),
            "leaf" => (
                "push %ecx; call Lfl; add $4,%esp",
                "Lfl: push %ebp; mov %esp,%ebp; mov 8(%ebp),%eax; add %eax,%edx; pop %ebp; ret",
            ),
            // the leaf without a flag-setting last instruction (the price of i386's live flags
            // at a RET is the difference)
            "leaf_lea" => (
                "push %ecx; call Lfl; add $4,%esp",
                "Lfl: push %ebp; mov %esp,%ebp; mov 8(%ebp),%eax; lea (%edx,%eax),%edx; pop %ebp; ret",
            ),
            "chain" => (
                "push %ecx; call Lf1; add $4,%esp",
                "Lf1: push %ebp; mov %esp,%ebp; pushl 8(%ebp); call Lf2; add $4,%esp; pop %ebp; ret; \
                 Lf2: push %esi; mov 8(%esp),%eax; call Lf3; pop %esi; ret; \
                 Lf3: lea 1(%edx,%eax),%edx; ret",
            ),
            "vcall" => (
                "lea 0x200(%ebx),%esi; mov (%esi),%eax; push %esi; call *8(%eax); add $4,%esp",
                "Lfa: mov 4(%esp),%eax; lea 1(%edx),%edx; ret; Lfb: mov 4(%esp),%eax; lea 2(%edx),%edx; ret",
            ),
            "poly" => (
                "mov %ecx,%eax; and $1,%eax; shl $4,%eax; lea 0x200(%ebx,%eax),%esi; mov (%esi),%eax; \
                 push %esi; call *8(%eax); add $4,%esp",
                "Lfa: mov 4(%esp),%eax; lea 1(%edx),%edx; ret; Lfb: mov 4(%esp),%eax; lea 2(%edx),%edx; ret",
            ),
            "switch" => (
                "mov %ecx,%eax; and $3,%eax; jmp *0x300(%ebx,%eax,4); \
                 Lc0: lea 1(%edx),%edx; jmp 2f; Lc1: lea 2(%edx),%edx; jmp 2f; \
                 Lc2: lea 3(%edx),%edx; jmp 2f; Lc3: lea 4(%edx),%edx; 2:",
                "",
            ),
            // a call into an import thunk (`jmp [slot]`, as linkers emit for imports), one
            // target
            "ithunk" => (
                "push %ecx; call Lth; add $4,%esp",
                "Lth: jmp *0x340(%ebx); Lt0: mov 4(%esp),%eax; lea 1(%edx,%eax),%edx; ret",
            ),
            // a call chain whose innermost function takes its own address with `call $+5; pop`
            "thunk" => (
                "push %ecx; call Lg1; add $4,%esp",
                "Lg1: call Lg2; lea 1(%edx),%edx; ret; \
                 Lg2: push %ebx; call 8f; 8: pop %ebx; lea 1(%edx),%edx; pop %ebx; ret",
            ),
            // a carry kept through INC into ADC (the 64-bit counter idiom)
            "cfkeep" => (
                "mov %ecx,%eax; shl $28,%eax; add %eax,%edi; inc %esi; adc $0,%edx",
                "",
            ),
            // the callee returns its result in ZF (a compare helper), read after the call
            "flagret" => (
                "mov %ecx,%eax; call Lfz; jne 3f; lea 1(%edx),%edx; 3:",
                "Lfz: and $7,%eax; ret",
            ),
            // a self-loop whose head is a call into a callee that reads the loop's carry
            "callhead" => (
                "call Ladc; mov %ecx,%eax; shl $28,%eax; add %eax,%edi",
                "Ladc: adc $0,%edx; ret",
            ),
            // a compare's flags read after the address-of-self idiom
            "pushnext" => (
                "mov %ecx,%eax; and $3,%eax; cmp $1,%eax; call 8f; 8: pop %eax; jne 3f; \
                 lea 1(%edx),%edx; 3:",
                "",
            ),
            // a ray/box slab test in ymm (the textbook method): two box planes loaded,
            // origin and inverse direction loop-invariant, tnear/tfar accumulated, the
            // address computed in integer code in between
            "slab" => (
                "mov %ecx,%eax; and $7,%eax; shl $6,%eax; lea 0x400(%ebx,%eax),%esi; \
                 vmovups (%esi),%ymm0; vmovups 32(%esi),%ymm1; vsubps %ymm4,%ymm0,%ymm0; \
                 vsubps %ymm4,%ymm1,%ymm1; vmulps %ymm5,%ymm0,%ymm0; vmulps %ymm5,%ymm1,%ymm1; \
                 vminps %ymm1,%ymm0,%ymm2; vmaxps %ymm1,%ymm0,%ymm3; vmaxps %ymm2,%ymm6,%ymm6; \
                 vminps %ymm3,%ymm7,%ymm7; lea 1(%edx),%edx",
                "",
            ),
            // a switch's compare tree: one CMP read by two Jccs (`je; jl`), twice
            "tree" => (
                "mov %ecx,%eax; and $7,%eax; cmp $3,%eax; je 4f; jl 5f; cmp $5,%eax; je 6f; jg 3f; \
                 lea 5(%edx),%edx; jmp 2f; 4: lea 1(%edx),%edx; jmp 2f; 5: lea 2(%edx),%edx; jmp 2f; \
                 6: lea 3(%edx),%edx; jmp 2f; 3: lea 4(%edx),%edx; 2:",
                "",
            ),
            // a three-way compare (`jb; ja`, a comparator) whose first target reads CF: the
            // CMP's lazy-flags store stays
            "cmp3" => (
                "mov %ecx,%eax; and $3,%eax; cmp $1,%eax; jb 4f; ja 5f; lea 1(%edx),%edx; jmp 2f; \
                 4: adc $1,%edx; jmp 2f; 5: lea 3(%edx),%edx; 2:",
                "",
            ),
            // the compare after a call (a callee's result tested three ways)
            "callcmp" => (
                "push %ecx; call Lfc; add $4,%esp; cmp $2,%eax; jl 4f; jg 5f; lea 1(%edx),%edx; jmp 2f; \
                 4: lea 2(%edx),%edx; jmp 2f; 5: lea 3(%edx),%edx; 2:",
                "Lfc: mov 4(%esp),%eax; and $3,%eax; ret",
            ),
            // SUB read by JE and JS (a signed range split), byte compare read by JE and JB
            "subtree" => (
                "mov %ecx,%eax; and $3,%eax; sub $1,%eax; je 4f; js 5f; lea 1(%edx),%edx; \
                 4: cmp $0x40,%cl; je 5f; jb 6f; lea 2(%edx),%edx; jmp 2f; \
                 5: lea 3(%edx),%edx; jmp 2f; 6: lea 4(%edx),%edx; 2:",
                "",
            ),
            "avxbr" => (
                "vcvtsi2ss %ecx,%xmm4,%xmm4; vbroadcastss %xmm4,%ymm4; vaddps %ymm1,%ymm4,%ymm0; \
                 test $1,%cl; jz 2f; vmulps %ymm2,%ymm0,%ymm0; 2: vaddps %ymm0,%ymm3,%ymm3; lea 1(%edx),%edx",
                "",
            ),
            // x87 loops split by a Jcc (lever zone_links): the loop head starts with integer
            // work, or with the x87 load (its back edges stay in the zone too), or compares
            // through FNSTSW/TEST (as compilers before SSE do); x87ftz is x87lp under MXCSR
            // FTZ|DAZ, where every zone switch is an MSR FPCR
            "x87br" => (
                "mov %ecx,0x400(%ebx); fildl 0x400(%ebx); fmul %st(1),%st; fcomi %st(2),%st; jb 2f; \
                 fsub %st(2),%st; 2: faddp %st,%st(3); fld %st(2); fstpl 0x410(%ebx); lea 1(%edx),%edx",
                "",
            ),
            "x87lp" | "x87ftz" => (
                "fildl 0x400(%ebx); fmul %st(1),%st; fcomi %st(2),%st; jb 2f; fsub %st(2),%st; \
                 2: faddp %st,%st(3); fld %st(2); fstpl 0x410(%ebx); lea 1(%edx),%edx; \
                 lea -1(%ecx),%eax; mov %eax,0x400(%ebx)",
                "",
            ),
            "x87sw" => (
                "fildl 0x400(%ebx); fcom %st(2); fnstsw %ax; test $1,%ah; jnz 2f; fsub %st(2),%st; \
                 2: faddp %st,%st(3); fld %st(2); fstpl 0x410(%ebx); lea 1(%edx),%edx; \
                 lea -1(%ecx),%eax; mov %eax,0x400(%ebx)",
                "",
            ),
            // a truncating conversion as old compilers' _ftol does it: the control word saved,
            // RC set to truncate, FISTP, the word back (FLDCW twice per iteration)
            "x87cw" => (
                "fildl 0x400(%ebx); fmul %st(2),%st; fnstcw 0x420(%ebx); movzwl 0x420(%ebx),%eax; \
                 or $0xc00,%eax; mov %eax,0x424(%ebx); fldcw 0x424(%ebx); fistpl 0x428(%ebx); \
                 fldcw 0x420(%ebx); add 0x428(%ebx),%edx; lea -1(%ecx),%eax; mov %eax,0x400(%ebx)",
                "",
            ),
            // the SSE twin: MXCSR's RC set to truncate around a conversion (LDMXCSR twice)
            "mxcw" => (
                "stmxcsr 0x420(%ebx); mov 0x420(%ebx),%eax; or $0x6000,%eax; \
                 mov %eax,0x424(%ebx); ldmxcsr 0x424(%ebx); cvtsi2sd %ecx,%xmm0; addsd %xmm0,%xmm0; \
                 cvttsd2si %xmm0,%eax; ldmxcsr 0x420(%ebx); add %eax,%edx",
                "",
            ),
            // x87 arithmetic runs (Config::x87_f64, docs/designs/x86-x87-f64.md) under the control
            // word their suffix names (none: 53-bit, 24: 24-bit, 64: 64-bit precision), summed into
            // the stack's ST(3): a D3D9-era transform term in floats, a Horner polynomial in
            // doubles, a square root and two divisions; the sum's bits go to EDX
            k if k.starts_with("x87dot") => (
                "flds 0x480(%ebx); fmuls 0x484(%ebx); flds 0x488(%ebx); fmuls 0x48c(%ebx); faddp; \
                 flds 0x490(%ebx); fmuls 0x494(%ebx); faddp; fadds 0x498(%ebx); faddp %st,%st(4); \
                 fld %st(3); fstps 0x410(%ebx); xor 0x410(%ebx),%edx; lea 1(%edx),%edx",
                "",
            ),
            k if k.starts_with("x87horn") => (
                "fldl 0x4c0(%ebx); fmull 0x4c8(%ebx); faddl 0x4d0(%ebx); fmull 0x4c8(%ebx); \
                 faddl 0x4d8(%ebx); fmull 0x4c8(%ebx); faddl 0x4e0(%ebx); faddp %st,%st(4); \
                 fld %st(3); fstpl 0x410(%ebx); xor 0x410(%ebx),%edx; lea 1(%edx),%edx",
                "",
            ),
            k if k.starts_with("x87sqd") => (
                "fldl 0x4c0(%ebx); fld %st(0); fmul %st(1),%st; faddl 0x4d0(%ebx); fsqrt; \
                 fdivr %st(1),%st; fdivl 0x4c8(%ebx); faddp %st,%st(5); fstp %st(0); fld %st(3); \
                 fstpl 0x410(%ebx); xor 0x410(%ebx),%edx; lea 1(%edx),%edx",
                "",
            ),
            // a lighting term (DirectXMath's SSE4 XMVector3Dot): N.L, clamped, scaled
            "dpps" => (
                "movups 0x400(%ebx),%xmm0; movups 0x410(%ebx),%xmm1; dpps $0x7f,%xmm1,%xmm0; \
                 maxss %xmm7,%xmm0; mulss 0x420(%ebx),%xmm0; cvttss2si %xmm0,%eax; add %eax,%edx",
                "",
            ),
            // fixed-point audio or video filtering (SSSE3): a Q15 multiply, pair sums, levels
            "ssse3" => (
                "movdqu 0x400(%ebx),%xmm0; movdqu 0x410(%ebx),%xmm1; pmulhrsw %xmm1,%xmm0; \
                 phaddw %xmm0,%xmm0; pabsw %xmm0,%xmm0; paddw %xmm0,%xmm6; movd %xmm6,%eax; \
                 add %eax,%edx",
                "",
            ),
            // floats scaled and rounded to integers (VEX.128 VCVTPS2DQ), summed
            "cvt" => (
                "vmovups 0x400(%ebx),%xmm0; vmulps 0x420(%ebx),%xmm0,%xmm0; vcvtps2dq %xmm0,%xmm1; \
                 vpaddd %xmm1,%xmm6,%xmm6; vmovd %xmm6,%eax; add %eax,%edx",
                "",
            ),
            // XPERF-DISPATCH (docs/designs/x86-dispatch2.md): ZF/SF of a known SBB/ADC byte
            // (Octane's `cond cc=5 kind=10 size=1`), and INC/DEC after a shift in another block
            "sbbne" => (
                "mov %ecx,%eax; and $3,%eax; cmp $2,%eax; sbb %al,%al; jne 3f; lea 1(%edx),%edx; \
                 3: mov %ecx,%eax; shr $1,%eax; adc $0x7e,%al; js 4f; lea 2(%edx),%edx; 4:",
                "",
            ),
            "shlinc" => (
                "mov %ecx,%eax; shl $29,%eax; jne 5f; lea 1(%edx),%edx; 5: inc %esi; adc $0,%edx; \
                 mov %ecx,%eax; shr $2,%eax; jne 6f; lea 2(%edx),%edx; 6: dec %edi; adc $0,%edx",
                "",
            ),
            // recursion six deep (a call to a lower address: a back edge) and back
            "rec" => (
                "mov $6,%eax; call Lr",
                "Lr: dec %eax; jz 9f; call Lr; 9: lea 1(%edx),%edx; ret",
            ),
            k => panic!("kernel {k}"),
        }
    } else {
        match name {
            "leaf" => (
                "mov %rcx,%r8; call Lfl",
                "Lfl: push %rbp; mov %rsp,%rbp; mov %r8,%rax; add %rax,%rdx; pop %rbp; ret",
            ),
            "chain" => (
                "mov %rcx,%r8; call Lf1",
                "Lf1: push %rbp; mov %rsp,%rbp; sub $32,%rsp; call Lf2; add $32,%rsp; pop %rbp; ret; \
                 Lf2: push %rsi; mov %r8,%rax; call Lf3; pop %rsi; ret; \
                 Lf3: lea 1(%rdx,%rax),%rdx; ret",
            ),
            "vcall" => (
                "lea 0x200(%rbx),%rsi; mov (%rsi),%rax; mov %rsi,%r9; call *16(%rax)",
                "Lfa: mov %r9,%rax; lea 1(%rdx),%rdx; ret; Lfb: mov %r9,%rax; lea 2(%rdx),%rdx; ret",
            ),
            "poly" => (
                "mov %ecx,%eax; and $1,%eax; shl $4,%eax; lea 0x200(%rbx,%rax),%rsi; mov (%rsi),%rax; \
                 mov %rsi,%r9; call *16(%rax)",
                "Lfa: mov %r9,%rax; lea 1(%rdx),%rdx; ret; Lfb: mov %r9,%rax; lea 2(%rdx),%rdx; ret",
            ),
            "cfkeep" => (
                "mov %rcx,%rax; shl $60,%rax; add %rax,%rdi; inc %rsi; adc $0,%rdx",
                "",
            ),
            "ithunk" => (
                "mov %rcx,%r8; call Lth",
                "Lth: jmp *0x340(%rbx); Lt0: mov %r8,%rax; lea 1(%rdx,%rax),%rdx; ret",
            ),
            "x87lp" => (
                "fildl 0x400(%rbx); fmul %st(1),%st; fcomi %st(2),%st; jb 2f; fsub %st(2),%st; \
                 2: faddp %st,%st(3); fld %st(2); fstpl 0x410(%rbx); lea 1(%rdx),%rdx; \
                 lea -1(%rcx),%rax; mov %eax,0x400(%rbx)",
                "",
            ),
            "x87cw" => (
                "fildl 0x400(%rbx); fmul %st(2),%st; fnstcw 0x420(%rbx); movzwl 0x420(%rbx),%eax; \
                 or $0xc00,%eax; mov %eax,0x424(%rbx); fldcw 0x424(%rbx); fistpl 0x428(%rbx); \
                 fldcw 0x420(%rbx); add 0x428(%rbx),%edx; lea -1(%rcx),%rax; mov %eax,0x400(%rbx)",
                "",
            ),
            "mxcw" => (
                "stmxcsr 0x420(%rbx); mov 0x420(%rbx),%eax; or $0x6000,%eax; \
                 mov %eax,0x424(%rbx); ldmxcsr 0x424(%rbx); cvtsi2sd %ecx,%xmm0; addsd %xmm0,%xmm0; \
                 cvttsd2si %xmm0,%eax; ldmxcsr 0x420(%rbx); add %eax,%edx",
                "",
            ),
            "switch" => (
                "mov %ecx,%eax; and $3,%eax; jmp *0x300(%rbx,%rax,8); \
                 Lc0: lea 1(%rdx),%rdx; jmp 2f; Lc1: lea 2(%rdx),%rdx; jmp 2f; \
                 Lc2: lea 3(%rdx),%rdx; jmp 2f; Lc3: lea 4(%rdx),%rdx; 2:",
                "",
            ),
            "pushnext" => (
                "mov %ecx,%eax; and $3,%eax; cmp $1,%eax; call 8f; 8: pop %rax; jne 3f; \
                 lea 1(%rdx),%rdx; 3:",
                "",
            ),
            "slab" => (
                "mov %ecx,%eax; and $7,%eax; shl $6,%eax; lea 0x400(%rbx,%rax),%rsi; \
                 vmovups (%rsi),%ymm0; vmovups 32(%rsi),%ymm1; vsubps %ymm8,%ymm0,%ymm0; \
                 vsubps %ymm8,%ymm1,%ymm1; vmulps %ymm9,%ymm0,%ymm0; vmulps %ymm9,%ymm1,%ymm1; \
                 vminps %ymm1,%ymm0,%ymm2; vmaxps %ymm1,%ymm0,%ymm3; vmaxps %ymm2,%ymm10,%ymm10; \
                 vminps %ymm3,%ymm11,%ymm11; lea 1(%rdx),%rdx",
                "",
            ),
            // a vertex transform (x, y, z broadcast, times three loop-invariant matrix rows,
            // plus the translation row), stored
            "xform" => (
                "mov %ecx,%eax; and $15,%eax; shl $4,%eax; vbroadcastss 0x400(%rbx,%rax),%ymm0; \
                 vbroadcastss 0x404(%rbx,%rax),%ymm1; vbroadcastss 0x408(%rbx,%rax),%ymm2; \
                 vmulps %ymm12,%ymm0,%ymm0; vmulps %ymm13,%ymm1,%ymm1; vmulps %ymm14,%ymm2,%ymm2; \
                 vaddps %ymm1,%ymm0,%ymm0; vaddps %ymm2,%ymm0,%ymm0; vaddps %ymm15,%ymm0,%ymm0; \
                 mov %ecx,%eax; and $7,%eax; shl $5,%eax; vmovups %ymm0,0xc00(%rbx,%rax); \
                 add %eax,%edx",
                "",
            ),
            // a dot product: the accumulators' upper halves carried from iteration to
            // iteration
            "dot" => (
                "mov %ecx,%eax; and $7,%eax; shl $5,%eax; vmovups 0x400(%rbx,%rax),%ymm0; \
                 vmulps 0x500(%rbx,%rax),%ymm0,%ymm0; vaddps %ymm0,%ymm10,%ymm10; \
                 vmulps %ymm0,%ymm9,%ymm1; vaddps %ymm1,%ymm11,%ymm11; inc %edx",
                "",
            ),
            // the slab test with integer forms outside keeps_ycache between the VEX ones
            // (a select of the hit index, a flag kept in a byte)
            "slab_sel" => (
                "mov %ecx,%eax; and $7,%eax; shl $6,%eax; lea 0x400(%rbx,%rax),%rsi; \
                 vmovups (%rsi),%ymm0; vsubps %ymm8,%ymm0,%ymm0; vmulps %ymm9,%ymm0,%ymm0; \
                 cmp $0x80,%eax; cmovb %ecx,%edx; setb %r8b; \
                 vmaxps %ymm0,%ymm10,%ymm10; vminps %ymm0,%ymm11,%ymm11; \
                 movzx %r8b,%eax; add %eax,%edi; lea 1(%rdx),%rdx",
                "",
            ),
            // (equivalence only) copies that change registers every iteration, shared by
            // two YMM registers after a move, and swapped: the back edge's moves into the
            // loop head's registers go in cycles
            "yrot" => (
                "vaddps %ymm9,%ymm8,%ymm10; vmovaps %ymm9,%ymm8; vmovaps %ymm10,%ymm9; \
                 vmulps %ymm12,%ymm11,%ymm13; vmovaps %ymm12,%ymm11; vmovaps %ymm13,%ymm12; \
                 vaddps %ymm15,%ymm14,%ymm14; vmovaps %ymm1,%ymm15; vmovaps %ymm14,%ymm1; \
                 vxorps %ymm2,%ymm2,%ymm2; vaddps %ymm2,%ymm0,%ymm0; vmovaps %ymm3,%ymm4; \
                 vmovaps %ymm5,%ymm3; vmovaps %ymm4,%ymm5; vmovaps %ymm7,%ymm6; inc %edx",
                "",
            ),
            "tree" => (
                "mov %rcx,%rax; and $7,%rax; cmp $3,%rax; je 4f; jl 5f; cmp $5,%rax; je 6f; jg 3f; \
                 lea 5(%rdx),%rdx; jmp 2f; 4: lea 1(%rdx),%rdx; jmp 2f; 5: lea 2(%rdx),%rdx; jmp 2f; \
                 6: lea 3(%rdx),%rdx; jmp 2f; 3: lea 4(%rdx),%rdx; 2:",
                "",
            ),
            "cmp3" => (
                "mov %ecx,%eax; and $3,%eax; cmp $1,%eax; jb 4f; ja 5f; lea 1(%rdx),%rdx; jmp 2f; \
                 4: adc $1,%rdx; jmp 2f; 5: lea 3(%rdx),%rdx; 2:",
                "",
            ),
            // the lighting term with DirectXMath's AVX path (VDPPS xmm)
            "dpps" => (
                "vmovups 0x400(%rbx),%xmm0; vdpps $0x7f,0x410(%rbx),%xmm0,%xmm0; \
                 vmaxss %xmm7,%xmm0,%xmm0; vmulss 0x420(%rbx),%xmm0,%xmm0; vcvttss2si %xmm0,%eax; \
                 add %rax,%rdx",
                "",
            ),
            // the SSSE3 filter, VEX.256 (AVX2)
            "ssse3" => (
                "vmovdqu 0x400(%rbx),%ymm0; vpmulhrsw 0x420(%rbx),%ymm0,%ymm0; \
                 vphaddw %ymm0,%ymm0,%ymm0; vpabsw %ymm0,%ymm0; vpaddw %ymm0,%ymm6,%ymm6; \
                 vextracti128 $1,%ymm6,%xmm1; vpaddw %xmm1,%xmm6,%xmm1; vmovd %xmm1,%eax; \
                 add %rax,%rdx",
                "",
            ),
            // eight floats scaled and rounded to integers (VCVTPS2DQ ymm), summed
            "cvt" => (
                "vmovups 0x400(%rbx),%ymm0; vmulps 0x420(%rbx),%ymm0,%ymm0; vcvtps2dq %ymm0,%ymm1; \
                 vpaddd %ymm1,%ymm6,%ymm6; vextracti128 $1,%ymm6,%xmm2; vpaddd %xmm2,%xmm6,%xmm2; \
                 vmovd %xmm2,%eax; add %rax,%rdx",
                "",
            ),
            // (equivalence only) the back edge holds two YMM registers' equal upper halves in
            // one register, both read before written: the head must load each from its own
            // state on the first iteration: an inner self-loop entered (through a Jcc, which
            // ends the block before it) with ymm2 != ymm1, ymm4 keeping every iteration's sum
            "yshare" => (
                "vmovaps %ymm5,%ymm2; mov $3,%r9d; cmp %r9d,%r9d; je 3f; \
                 3: vaddps %ymm2,%ymm1,%ymm3; vaddps %ymm3,%ymm4,%ymm4; vmovaps %ymm1,%ymm2; \
                 dec %r9d; jnz 3b; inc %edx",
                "",
            ),
            "sbbne" => (
                "mov %ecx,%eax; and $3,%eax; cmp $2,%eax; sbb %al,%al; jne 3f; lea 1(%rdx),%rdx; \
                 3: mov %rcx,%rax; shr $1,%rax; adc $0x7e,%al; js 4f; lea 2(%rdx),%rdx; 4:",
                "",
            ),
            "shlinc" => (
                "mov %rcx,%rax; shl $61,%rax; jne 5f; lea 1(%rdx),%rdx; 5: inc %rsi; adc $0,%rdx; \
                 mov %rcx,%rax; shr $2,%rax; jne 6f; lea 2(%rdx),%rdx; 6: dec %rdi; adc $0,%rdx",
                "",
            ),
            "rec" => (
                "mov $6,%eax; call Lr",
                "Lr: dec %eax; jz 9f; call Lr; 9: lea 1(%rdx),%rdx; ret",
            ),
            // AVX2 SATD/transform forms after x264's (GPL-2.0-or-later, x264 project): 8-byte rows loaded and paired with VINSERTI128 m128
            // and VPUNPCKLQDQ, adjacent VPMADDUBSW by a shared multiplier (ymm7), sum/difference,
            // VPABSW, shift/VPOR/VPBLENDW word shuffle, VPMAXSW, and a VPMULHRSW / VBROADCASTI128
            // / VPBLENDD / VPMADDWD tail
            "satd" => (
                "mov %ecx,%eax; and $3,%eax; shl $5,%eax; lea 0x400(%rbx,%rax),%rsi; \
                 vmovq (%rsi),%xmm2; vinserti128 $1,0x20(%rsi),%ymm2,%ymm2; \
                 vmovq 0x08(%rsi),%xmm3; vinserti128 $1,0x28(%rsi),%ymm3,%ymm3; \
                 vpunpcklqdq %ymm3,%ymm2,%ymm0; \
                 vmovq 0x80(%rsi),%xmm4; vinserti128 $1,0xa0(%rsi),%ymm4,%ymm4; \
                 vmovq 0x88(%rsi),%xmm5; vinserti128 $1,0xa8(%rsi),%ymm5,%ymm5; \
                 vpunpcklqdq %ymm5,%ymm4,%ymm1; \
                 vpmaddubsw %ymm7,%ymm1,%ymm1; vpmaddubsw %ymm7,%ymm0,%ymm0; \
                 vpaddw %ymm1,%ymm0,%ymm2; vpsubw %ymm1,%ymm0,%ymm3; \
                 vpabsw %ymm2,%ymm2; vpabsw %ymm3,%ymm3; \
                 vpsrld $16,%ymm2,%ymm4; vpslld $16,%ymm3,%ymm5; vpor %ymm4,%ymm5,%ymm4; \
                 vpblendw $0x55,%ymm2,%ymm3,%ymm5; \
                 vpmaxsw %ymm4,%ymm5,%ymm5; vpaddw %ymm5,%ymm6,%ymm6; \
                 vpmulhrsw %ymm7,%ymm5,%ymm4; vpaddw %ymm4,%ymm8,%ymm8; \
                 vbroadcasti128 0x200(%rsi),%ymm9; vpaddd %ymm9,%ymm10,%ymm10; \
                 vpblendd $0x5c,%ymm9,%ymm10,%ymm11; vpmaddwd %ymm11,%ymm11,%ymm12; \
                 vpaddd %ymm12,%ymm13,%ymm13; inc %edx",
                "",
            ),
            // MMX and SSE2 SAD/average forms (PSADBW, PAVGB, PABSW, PSIGNW, PMADDUBSW,
            // PMULHRSW, PALIGNR, PMULHUW on MMX) and VPSADBW ymm
            "sad" => (
                "mov %ecx,%eax; and $7,%eax; shl $4,%eax; movq 0x400(%rbx,%rax),%mm0; \
                 psadbw 0x480(%rbx,%rax),%mm0; paddw %mm0,%mm1; movq 0x408(%rbx,%rax),%mm2; \
                 pavgb 0x488(%rbx,%rax),%mm2; pabsw %mm2,%mm3; psignw %mm1,%mm3; paddw %mm3,%mm4; \
                 pmaddubsw %mm2,%mm5; pmulhrsw %mm4,%mm6; palignr $5,%mm2,%mm6; \
                 pmulhuw %mm3,%mm7; paddw %mm7,%mm5; psadbw %xmm1,%xmm2; paddq %xmm2,%xmm3; \
                 vpsadbw 0x500(%rbx,%rax),%ymm9,%ymm10; vpaddq %ymm10,%ymm11,%ymm11; \
                 pavgb %xmm4,%xmm5; movd %mm1,%eax; add %rax,%rdx",
                "",
            ),
            // OPT-X64 MADDKEEP (Config::maddubs_keep): adjacent VPMADDUBSW by one multiplier
            // (256 after 256, 256 after 128), one whose destination is the multiplier, the
            // multiplier rewritten between two, a legacy PMADDUBSW between, memory multipliers
            "madd" => (
                "vpmaddubsw %ymm7,%ymm0,%ymm1; vpmaddubsw %ymm7,%ymm2,%ymm3; \
                 vpmaddubsw %xmm7,%xmm4,%xmm5; vpmaddubsw %ymm7,%ymm6,%ymm8; \
                 vpmaddubsw %ymm7,%ymm9,%ymm7; vpmaddubsw %ymm7,%ymm10,%ymm11; \
                 vpmaddubsw %ymm7,%ymm0,%ymm12; vpxor %ymm2,%ymm7,%ymm7; \
                 vpmaddubsw %ymm7,%ymm0,%ymm13; pmaddubsw %xmm7,%xmm14; \
                 vpmaddubsw %ymm7,%ymm14,%ymm15; vpmaddubsw %ymm15,%ymm15,%ymm15; \
                 vpmaddubsw 0x400(%rbx),%ymm1,%ymm2; vpmaddubsw 0x400(%rbx),%ymm3,%ymm4; \
                 vpmaddubsw %ymm4,%ymm3,%ymm0; vpmaddubsw %ymm4,%ymm0,%ymm9; \
                 vpaddw %ymm1,%ymm10,%ymm10; inc %edx",
                "",
            ),
            // OPT-X64 REPCHUNK (Config::rep_chunk): forward REP MOVS of 70..133 bytes apart,
            // overlapping 9 bytes ahead (element by element) and 16 behind, 160 ahead (a chunk
            // reads what an earlier one wrote); REP STOS of every size and odd counts
            "repmov" => (
                "push %rcx; mov %ecx,%eax; and $63,%eax; cld; lea 0x400(%rbx),%rsi; \
                 lea 0x700(%rbx),%rdi; lea 70(%rax),%ecx; rep movsb; lea 0x700(%rbx),%rsi; \
                 lea 0x709(%rbx),%rdi; lea 80(%rax),%ecx; rep movsb; lea 0x720(%rbx),%rsi; \
                 lea 0x710(%rbx),%rdi; mov $40,%ecx; rep movsw; mov %rdx,%rax; \
                 lea 0x800(%rbx),%rdi; mov $37,%ecx; rep stosq; lea 0x940(%rbx),%rdi; \
                 mov $131,%ecx; rep stosb; lea 0x9c8(%rbx),%rdi; mov $33,%ecx; rep stosw; \
                 lea 0xa10(%rbx),%rdi; mov $17,%ecx; rep stosl; lea 0xa60(%rbx),%rsi; \
                 lea 0xb00(%rbx),%rdi; mov $25,%ecx; rep movsq; pop %rcx; \
                 movzbl 0x713(%rbx),%eax; add %rax,%rdx; movzbl 0xb9f(%rbx),%eax; \
                 add %rax,%rdx; inc %edx",
                "",
            ),
            k => panic!("kernel {k}"),
        }
    }
}

/// Branchy integer kernels for tier-1 local regions (docs/designs/x86-region-tier1.md), one
/// text for both modes: `B` is the table base (EBX/RBX), `A`, `S`, `D` are EAX/RAX, ESI/RSI and
/// EDI/RDI as address registers. The x86-emulator.md 7.5 outliers: a sieve (an inner loop
/// under an if), a strlen-style byte scan, and a LIKE-style matcher (`_` and `%`, no
/// backtracking); and the flag shapes a region keeps across its internal edges.
fn region_kernel(name: &str, bits32: bool) -> Option<&'static str> {
    let body = match name {
        // a loop with an if/else
        "ifelse" => {
            "mov %ecx,%eax; and $3,%eax; cmp $1,%eax; jne 3f; add $5,%edx; jmp 2f; \
                     3: sub $1,%edx; 2:"
        }
        // nested ifs: four paths
        "nested" => {
            "test $1,%cl; jz 3f; test $2,%cl; jz 4f; add $7,%edx; jmp 2f; \
                     4: add $3,%edx; jmp 2f; 3: test $4,%cl; jnz 5f; inc %edx; jmp 2f; \
                     5: add $2,%edx; 2:"
        }
        // a CMP's CF read on both paths of its own Jcc
        "cfchain" => {
            "mov %ecx,%eax; and $7,%eax; cmp $3,%eax; jb 4f; adc $0,%edx; jmp 2f; \
                      4: adc $1,%edx; 2:"
        }
        // the carry of an ADD kept through a Jcc on it and an INC on one path, into ADC
        "cfloop" => "mov %ecx,%eax; shl $28,%eax; add %eax,%edi; jc 3f; inc %esi; 3: adc $0,%edx",
        // PF read by the fork, AF and PF read through PUSHF on both paths
        "pfaf" => {
            "mov %ecx,%eax; add $0x0f,%al; jp 4f; pushf; pop A; and $0xd5,%eax; \
                   add %eax,%edx; jmp 2f; 4: pushf; pop A; and $0xd5,%eax; inc %eax; add %eax,%edx; 2:"
        }
        // SETcc after a fork, on both paths
        "setcc" => {
            "mov %ecx,%eax; and $7,%eax; cmp $5,%eax; ja 4f; setb %al; movzbl %al,%eax; \
                    add %eax,%edx; jmp 2f; 4: sete %al; movzbl %al,%eax; add $3,%eax; add %eax,%edx; 2:"
        }
        // a Jcc chain (Config::nzcv_into_jcc) whose first Jcc leaves backward into an ADC of
        // the CMP's carry before the fork that starts the region
        "chainx" => {
            "jmp 3f; 6: adc $0,%edx; jmp 2f; 3: mov %ecx,%eax; and $3,%eax; cmp $1,%eax; \
                     jb 6b; ja 5f; add $1,%edx; jmp 2f; 5: add $3,%edx; 2:"
        }
        // a three-way compare
        "tree3" => {
            "mov %ecx,%eax; and $3,%eax; cmp $1,%eax; jb 4f; ja 5f; add $1,%edx; jmp 2f; \
                    4: add $2,%edx; jmp 2f; 5: add $3,%edx; 2:"
        }
        // sieve-style: if (!mark[i]) toggle every i-th mark from 2i on (the toggle keeps work
        // in every round)
        "sieve" => {
            "mov %ecx,%eax; and $31,%eax; add $2,%eax; cmpb $0,0x400(B,A); jne 2f; \
                    mov %eax,%esi; add %esi,%esi; 5: xorb $1,0x400(B,S); add %eax,%esi; \
                    cmp $0x1ff,%esi; jbe 5b; inc %edx; 2:"
        }
        // strlen-style: a NUL put at 0..15 in a run of 32 'a's, scanned for, taken out again
        "scan" => {
            "mov %ecx,%edi; and $15,%edi; movb $0,0x400(B,D); lea 0x400(B),S; \
                   5: movzbl (S),%eax; inc S; test %eax,%eax; jnz 5b; sub B,S; \
                   lea -0x401(S),A; add %eax,%edx; movb $0x61,0x400(B,D)"
        }
        // LIKE-style: one character of the string changed per round (to a, b, c or d), then
        // matched against `_%b%c%`
        "like" => {
            "imul $7,%ecx,%edi; and $31,%edi; mov %ecx,%eax; and $3,%eax; \
                   add $0x61,%eax; movb %al,0x400(B,D); lea 0x400(B),S; lea 0x500(B),D; \
                   5: movzbl (D),%eax; test %eax,%eax; jz 8f; cmp $0x25,%eax; je 6f; \
                   cmpb $0,(S); je 9f; cmp $0x5f,%eax; je 7f; cmpb %al,(S); jne 9f; \
                   7: inc S; inc D; jmp 5b; \
                   6: inc D; movzbl (D),%eax; 10: cmpb $0,(S); je 9f; cmpb %al,(S); je 5b; \
                   inc S; jmp 10b; \
                   8: inc %edx; 9:"
        }
        _ => return None,
    };
    let (b, a, s, d) = if bits32 {
        ("%ebx", "%eax", "%esi", "%edi")
    } else {
        ("%rbx", "%rax", "%rsi", "%rdi")
    };
    let mut out = String::new();
    for c in body.chars() {
        match c {
            'B' => out.push_str(b),
            'A' => out.push_str(a),
            'S' => out.push_str(s),
            'D' => out.push_str(d),
            c => out.push(c),
        }
    }
    Some(Box::leak(out.into_boxed_str()))
}

/// The region kernels (both modes).
const REGION_KERNELS: &[&str] = &[
    "ifelse", "nested", "cfchain", "cfloop", "pfaf", "setcc", "chainx", "tree3", "sieve", "scan",
    "like",
];

/// Setup before the loop (the float kernels' constants; the x87 kernels' stack is 1, 2, 1, 0
/// under a 53-bit control word, the Windows default, and their counter is in memory too).
fn init(name: &str, bits32: bool) -> String {
    let b = if bits32 { "%ebx" } else { "%rbx" };
    match name {
        "avxbr" => "mov $0x3f800000,%eax; vmovd %eax,%xmm1; vbroadcastss %xmm1,%ymm1; \
                    mov $0x3f000000,%eax; vmovd %eax,%xmm2; vbroadcastss %xmm2,%ymm2; \
                    vxorps %ymm3,%ymm3,%ymm3; "
            .to_string(),
        k if k.starts_with("x87") => {
            let cw = if k.ends_with("24") {
                0x07f
            } else if k.ends_with("64") {
                0x37f
            } else {
                0x27f
            };
            let mut s =
                format!("movl ${cw:#x},0x404({b}); fldcw 0x404({b}); mov %ecx,0x400({b}); ");
            // the run kernels' operands: floats at 0x480, doubles (24-bit: a run at PC 24 takes
            // them) at 0x4c0; and SW.PE and MXCSR.PE set first (an inexact 1/3, LDMXCSR), as they
            // stay in real code (both sticky): a run at PC 24 needs both (with exact arithmetic
            // alone, the dot and Horner kernels' runs would skip at every entry). MXCSR.PE set
            // also keeps the JIT's x87 inexact results (which set it, 10.47) equal to the
            // interpreter's.
            if k.starts_with("x87dot") || k.starts_with("x87horn") || k.starts_with("x87sqd") {
                s.push_str(&format!(
                    "fld1; fld1; fadd %st(1),%st; fadd %st(1),%st; fdivrp; fstp %st(0); \
                     movl $0x1fa0,0x40c({b}); ldmxcsr 0x40c({b}); "
                ));
            }
            for (k, v) in [1.5f32, -0.75, 2.25, 0.5, 0.375, 1.25, 3.0]
                .iter()
                .enumerate()
            {
                s.push_str(&format!(
                    "movl ${:#x},{:#x}({b}); ",
                    v.to_bits(),
                    0x480 + 4 * k
                ));
            }
            for (k, v) in [0.625f64, 0.4375, 1.75, -0.8125, 2.5].iter().enumerate() {
                let bits = v.to_bits();
                s.push_str(&format!(
                    "movl ${:#x},{:#x}({b}); movl ${:#x},{:#x}({b}); ",
                    bits as u32,
                    0x4c0 + 8 * k,
                    bits >> 32,
                    0x4c4 + 8 * k
                ));
            }
            for v in [0, 1, 2, 1] {
                s.push_str(&format!("movl ${v},0x408({b}); fildl 0x408({b}); "));
            }
            if k == "x87ftz" {
                s.push_str(&format!("movl $0x9fc0,0x40c({b}); ldmxcsr 0x40c({b}); "));
            }
            s
        }
        // 32 'a's and a NUL at 0x400, the pattern `_%b%c` (a prefix: `_%b%c%`) at 0x500
        "scan" | "like" => {
            let mut s = String::new();
            for k in 0..8 {
                s.push_str(&format!("movl $0x61616161,{:#x}({b}); ", 0x400 + 4 * k));
            }
            s.push_str(&format!(
                "movl $0,0x420({b}); movl $0x2562255f,0x500({b}); movl $0x63,0x504({b}); "
            ));
            s
        }
        _ => String::new(),
    }
}

/// The kernels of each mode.
const K32: &[&str] = &[
    "repmov",
    "leaf",
    "leaf_lea",
    "chain",
    "vcall",
    "poly",
    "switch",
    "ithunk",
    "thunk",
    "flagret",
    "cfkeep",
    "slab",
    "callhead",
    "pushnext",
    "tree",
    "cmp3",
    "callcmp",
    "subtree",
    "avxbr",
    "x87br",
    "x87lp",
    "x87sw",
    "x87ftz",
    "dpps",
    "ssse3",
    "cvt",
    "x87cw",
    "mxcw",
    "x87dot",
    "x87dot24",
    "x87horn",
    "x87horn24",
    "x87sqd",
    "x87sqd24",
    "sbbne",
    "shlinc",
    "rec",
];
const K64: &[&str] = &[
    "leaf", "chain", "vcall", "poly", "switch", "ithunk", "cfkeep", "slab", "xform", "dot",
    "slab_sel", "yrot", "pushnext", "tree", "cmp3", "x87lp", "dpps", "ssse3", "cvt", "yshare",
    "x87cw", "mxcw", "sbbne", "shlinc", "rec", "satd", "sad", "madd", "repmov",
];

/// The YMM kernels: their registers start from the floats at 0x400 and end stored at 0xe00
/// (the snapshot compares no upper half; the data does).
fn ymm_kernel(name: &str) -> bool {
    matches!(
        name,
        "slab" | "xform" | "dot" | "slab_sel" | "yrot" | "yshare" | "satd" | "sad" | "madd"
    )
}

/// The whole snippet: the table prologue, the loop, the functions (jumped over).
fn source(name: &str, bits32: bool) -> String {
    let (body, funcs) = kernel(name, bits32);
    let uses = |l: &str| body.contains(l) || funcs.contains(l);
    let mut pro = String::new();
    let (w, put): (u32, fn(&mut String, &str, u32)) = if bits32 {
        // EDI = the address of label 9 (the prologue's own `call; pop`, once)
        pro.push_str("call 9f; 9: pop %edi; ");
        (4, |pro, l, at| {
            pro.push_str(&format!(
                "lea ({l}-9b)(%edi),%eax; mov %eax,{at:#x}(%ebx); "
            ))
        })
    } else {
        (8, |pro, l, at| {
            pro.push_str(&format!("lea {l}(%rip),%rax; mov %rax,{at:#x}(%rbx); "))
        })
    };
    let (ax, bx) = if bits32 {
        ("%eax", "%ebx")
    } else {
        ("%rax", "%rbx")
    };
    if uses("Lfa:") {
        // vtables at 0x100 (fa) and 0x140 (fb), slot 2; objects at 0x200 and 0x210
        put(&mut pro, "Lfa", 0x100 + 2 * w);
        put(&mut pro, "Lfb", 0x140 + 2 * w);
        pro.push_str(&format!("lea 0x100({bx}),{ax}; mov {ax},0x200({bx}); "));
        pro.push_str(&format!("lea 0x140({bx}),{ax}; mov {ax},0x210({bx}); "));
    }
    if uses("Lt0:") {
        put(&mut pro, "Lt0", 0x340);
    }
    if uses("Lc0:") {
        for k in 0..4 {
            put(&mut pro, &format!("Lc{k}"), 0x300 + w * k);
        }
    }
    if FORMS_KERNELS.contains(&name) {
        // the float/integer vectors at 0x400..0x440 (1.5, -0.75, 2.25, 0.5, ... and Q15 words)
        for k in 0..16u32 {
            let v = [0x3fc0_0000u32, 0xbf40_0000, 0x4010_0000, 0x3f00_0000][k as usize % 4]
                ^ (k / 4) << 20;
            pro.push_str(&format!("movl ${v:#x},{:#x}({bx}); ", 0x400 + 4 * k));
        }
    }
    pro.push_str(&init(name, bits32));
    pro.push_str("xor %edx,%edx; ");
    let nymm = if bits32 { 8 } else { 16 };
    if ymm_kernel(name) {
        for k in 0..nymm {
            pro.push_str(&format!("vmovups {:#x}({bx}),%ymm{k}; ", 0x400 + 32 * k));
        }
    }
    let dec = if bits32 { "dec %ecx" } else { "dec %rcx" };
    let mut tail = if funcs.is_empty() {
        String::new()
    } else {
        format!("jmp 7f; {funcs}; 7:")
    };
    if ymm_kernel(name) {
        for k in 0..nymm {
            tail.push_str(&format!(" vmovups %ymm{k},{:#x}({bx});", 0xe00 + 32 * k));
        }
    }
    // after the loop the flags are written before they are read, as in real code (the end of
    // the snippet would otherwise keep every flag of the loop live)
    let tail = format!("{tail} xor %eax,%eax");
    format!("{pro}1: {body}; {dec}; jnz 1b; {tail}")
}

fn assemble(src: &str, bits32: bool) -> Vec<u8> {
    let src = format!(
        "{}_p:\n{}\n_e:\n",
        if bits32 { ".code32\n" } else { "" },
        src.replace("; ", "\n")
    );
    testkit::assemble(&src)
        .expect("assemble")
        .func("p")
        .to_vec()
}

/// Run kernel `name` for `iters` iterations; (state, data, JIT counters).
fn run(
    name: &str,
    bits32: bool,
    iters: u64,
    mode: Mode,
    cfg: Config,
) -> (Snap, Vec<u8>, Option<vmmate_x86::jit::Stats>) {
    let code = assemble(&source(name, bits32), bits32);
    let mut data = vec![0u8; 0x1000];
    // floats in [1, 2) for the YMM kernels, every YMM register's upper half different (the
    // others read nothing at 0x400 or above)
    for (k, w) in data[0x400..0xe00]
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .enumerate()
    {
        let v = 1.0f32 + ((k * 7 + k / 8) % 61) as f32 / 64.0;
        w.copy_from_slice(&v.to_bits().to_le_bytes());
    }
    let w = if bits32 {
        testkit::window32()
    } else {
        testkit::window()
    };
    let mut s = Snap {
        rflags: 0x202,
        mxcsr: 0x1f80,
        ..Snap::default()
    };
    s.gpr[1] = iters;
    s.gpr[3] = w.data;
    s.gpr[4] = w.data + 0x8000;
    let case = Case {
        name,
        code: &code,
        data: &data,
        snap: s,
        flag_mask: 0,
    };
    if bits32 {
        let (s, d) =
            testkit::run_emulated32(&case, mode, cfg).unwrap_or_else(|f| panic!("{name}: {f:?}"));
        (s, d, testkit::last_stats())
    } else {
        let mut emu = vmmate_x86::Emulator::with_config(mode, cfg);
        let (s, d) = testkit::run_emulated_on(&mut emu, true, &case, mode, cfg, |_| {})
            .unwrap_or_else(|f| panic!("{name}: {f:?}"));
        (s, d, emu.jit_stats())
    }
}

/// Interpreter-helper calls of the forms `Config::avxq` translates (MMX PSADBW, PMULH*,
/// PMADDWD, the SSSE3 group; VEX forms) made so far.
fn avxq_form_calls() -> u64 {
    jit::helper_profile()
        .iter()
        .filter(|(k, _)| {
            ["Pi(Sadbw", "Pi(MulHi16", "Pi(Maddwd", "Vx(", "V."]
                .iter()
                .any(|p| k.starts_with(p))
        })
        .map(|e| e.1)
        .sum()
}

/// Interpreter-helper calls made so far (the profile counts while `HELPER_PROFILE` is on).
fn helper_calls() -> u64 {
    jit::helper_profile().iter().map(|e| e.1).sum()
}

/// Every kernel, every lever combination: the JIT ends where the interpreter does. The x87
/// kernels run no helper (their slow paths call one); `FORMS_KERNELS` make no helper call
/// under `native_forms` (their slow paths for NaN sums and a directed MXCSR.RC are helper
/// sites); the others translate with no helper site.
fn equivalent(bits32: bool) {
    jit::HELPER_PROFILE.store(true, Ordering::SeqCst);
    fault::install_guest_faults();
    let _g = testkit::lock();
    let regions0 = jit::REGIONS.load(Ordering::Relaxed);
    let kernels = if bits32 { K32 } else { K64 };
    for &k in kernels.iter().chain(REGION_KERNELS) {
        let (si, di, _) = run(k, bits32, 37, Mode::Interp, Config::default());
        assert_ne!(si.gpr[2], 0, "{k}: the kernel did nothing");
        for &levers in COMBOS {
            let calls = helper_calls();
            let forms = avxq_form_calls();
            let (sj, dj, st) = run(k, bits32, 37, Mode::Jit, with_levers(levers));
            if AVXQ_KERNELS.contains(&k) && levers.contains("avxq") {
                assert_eq!(avxq_form_calls(), forms, "{k} [{levers}]: helper calls");
            }
            if FORMS_KERNELS.contains(&k) && levers.contains("native_forms") {
                assert_eq!(helper_calls(), calls, "{k} [{levers}]: helper calls");
            }
            let d = testkit::diff(&(si, di.clone()), &(sj, dj), 0);
            assert!(d.is_empty(), "{k} [{levers}]: {d}");
            let st = st.expect("jit stats");
            if k.starts_with("x87") {
                assert_eq!(
                    helper_calls(),
                    calls,
                    "{k} [{levers}]: {:?}",
                    jit::helper_profile()
                );
            } else if !FORMS_KERNELS.contains(&k)
                && k != "pfaf"
                && (!AVXQ_KERNELS.contains(&k) || levers.contains("avxq") && k != "sad")
            {
                // (pfaf's PUSHF reads the lazy flags through the helper; "sad": its MMX run's
                // entry check has a helper site, taken once)
                assert_eq!(st.helper_insts, 0, "{k} [{levers}]: {st:?}");
            }
        }
    }
    // (the region combos formed regions)
    assert!(jit::REGIONS.load(Ordering::Relaxed) > regions0);
}

#[test]
fn kernels_i386_match_the_interpreter() {
    if testkit::skip_i386() {
        return;
    }
    equivalent(true);
}

#[test]
fn kernels_x64_match_the_interpreter() {
    equivalent(false);
}

/// A callee rewrites the instruction its caller runs after the call, then returns: the
/// caller must run the new instruction. With `call_cont` that instruction's old translation
/// is in the caller's block, which the write drops (`Jit::invalidate_blocks_inner` patches
/// the continuation's NOP into a branch to its exit), so the RET goes through the dispatcher.
/// The callee writes in the fourth of five rounds, when its call is linked. The callee lives 32 KiB further on (two 16 KiB host pages), so the write does not drop the
/// callee's own block (which would leave generated code through the run loop).
fn callee_patches(bits32: bool) {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let src = if bits32 {
        "call 9f; 9: pop %edi; mov $5,%ecx; xor %edx,%edx; 1: call Lpatch; Lafter: mov $1,%eax; add %eax,%edx; dec %ecx; jnz 1b; jmp 7f; .p2align 15; Lpatch: cmp $2,%ecx; jne 8f; movb $12,(Lafter+1-9b)(%edi); 8: ret; 7: xor %eax,%eax"
    } else {
        "mov $5,%ecx; xor %edx,%edx; 1: call Lpatch; Lafter: mov $1,%eax; add %eax,%edx; dec %ecx; jnz 1b; jmp 7f; .p2align 15; Lpatch: cmp $2,%ecx; jne 8f; movb $12,(Lafter+1)(%rip); 8: ret; 7: xor %eax,%eax"
    };
    let code = assemble(src, bits32);
    let data = vec![0u8; 0x1000];
    let w = if bits32 {
        testkit::window32()
    } else {
        testkit::window()
    };
    let mut s = Snap {
        rflags: 0x202,
        mxcsr: 0x1f80,
        ..Snap::default()
    };
    s.gpr[3] = w.data;
    s.gpr[4] = w.data + 0x8000;
    let case = Case {
        name: "callee_patches",
        code: &code,
        data: &data,
        snap: s,
        flag_mask: 0,
    };
    let run = |mode, cfg| {
        if bits32 {
            testkit::run_emulated32(&case, mode, cfg).expect("run")
        } else {
            testkit::run_emulated(&case, mode, cfg).expect("run")
        }
    };
    let (si, _) = run(Mode::Interp, Config::default());
    // three rounds with the old instruction (the call is linked by then), then the write
    assert_eq!(si.gpr[2], 1 + 1 + 1 + 12 + 12);
    for &levers in COMBOS {
        let (sj, _) = run(Mode::Jit, with_levers(levers));
        assert_eq!(sj.gpr[2], si.gpr[2], "[{levers}]");
    }
}

/// Another thread rewrites the instruction after a call while this one is inside the callee:
/// once it has taken the drop, its return must run the new instruction (the call is linked by its
/// third round). It takes the drop in its run loop, which empties its return ring, so the return
/// goes through the dispatcher; the branch the drop patches into a `call_cont` continuation
/// (x86-emulator.md 10.47) is what `callee_patches` tests, on one thread.
fn other_thread_patches_continuation(levers: &str) {
    use std::sync::atomic::{AtomicU32, AtomicU64};
    fault::install_guest_faults();
    jit::smc::enable();
    let _g = testkit::lock();
    let code = assemble(
        "mov $5,%ecx; xor %edx,%edx; 1: call Lwait; mov $1,%eax; add %eax,%edx; dec %ecx; \
         jnz 1b; jmp 7f; .p2align 15; Lwait: mov %ecx,(%rbx); \
         2: cmp 4(%rbx),%ecx; jne 2b; ret; 7: nop",
        false,
    );
    assert_eq!(&code[12..17], &[0xb8, 1, 0, 0, 0], "the MOV after the call");
    let end = code.len() as u64;
    let len = 1 << 16;
    // SAFETY: a fresh private mapping for the guest code, unmapped below.
    let base = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            len,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    };
    assert_ne!(base, libc::MAP_FAILED);
    let base = base as u64;
    // SAFETY: inside the fresh mapping.
    unsafe { std::ptr::copy_nonoverlapping(code.as_ptr(), base as *mut u8, code.len()) };
    // [0]: the round the callee is in (spinning); [1]: the round that may return. Every round
    // spins, so the loop, its exit and the RET are linked before the write: nothing on the
    // way back passes the dispatcher, which empties a ring after a drop
    let flags: &'static [AtomicU32; 2] =
        Box::leak(Box::new([AtomicU32::new(0), AtomicU32::new(0)]));
    let edx = AtomicU64::new(0);
    let mut taken = false;
    let cfg = with_levers(levers);
    std::thread::scope(|s| {
        s.spawn(|| {
            let mut emu = vmmate_x86::Emulator::with_config(Mode::Jit, cfg);
            emu.add_exit(base + end);
            let mut stack = vec![0u64; 512];
            let mut cpu = vmmate_x86::CpuState::new();
            cpu.rip = base;
            cpu.gpr[3] = flags.as_ptr() as u64;
            cpu.gpr[4] = stack.as_mut_ptr() as u64 + 8 * 500;
            // SAFETY: the code, the flags and the stack are ours and live until the join.
            let e = unsafe { emu.run(&mut cpu) };
            assert_eq!(e, vmmate_x86::Exit::Boundary(base + end));
            edx.store(cpu.gpr[2], Ordering::SeqCst);
        });
        for round in (1..=5).rev() {
            while flags[0].load(Ordering::SeqCst) != round {
                std::thread::yield_now();
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
            if round == 2 {
                // SAFETY: the MOV's immediate in our mapping (the write faults on the tracked
                // page and drops the caller's block first).
                unsafe { std::ptr::write_volatile((base + 13) as *mut u8, 12) };
                // this thread is not the emulator's, so its write only queues the drop, and the
                // spinning thread may still run the old code (smc.rs, "Threads that are not
                // ours"): the return is asked for once that thread has taken the drop
                let t = std::time::Instant::now();
                while jit::smc::foreign_pending() && t.elapsed().as_secs() < 10 {
                    std::thread::yield_now();
                }
                // (checked after the scope, which waits for the spinning thread)
                taken = !jit::smc::foreign_pending();
            }
            flags[1].store(round, Ordering::SeqCst);
        }
    });
    // SAFETY: our mapping, no thread runs there any more.
    unsafe { libc::munmap(base as *mut libc::c_void, len) };
    assert!(taken, "[{levers}] the drop was never taken");
    // three rounds with the old instruction, then two with the new one
    assert_eq!(
        edx.load(Ordering::SeqCst),
        1 + 1 + 1 + 12 + 12,
        "[{levers}]"
    );
}

#[test]
fn other_thread_patches_its_callers_continuation() {
    for levers in ["", "call_cont", "every"] {
        other_thread_patches_continuation(levers);
    }
}

/// An inexact x87 result leaves MXCSR alone (x87 and SSE keep separate exception flags), in
/// the JIT as in the interpreter, under the double-precision CW 0x27f the x87 kernels load and
/// the default 0x37f. It fails lever-off (a base issue, not a lever's): an inexact FDIV, FSQRT
/// or FST to single sets MXCSR.PE in the JIT under either CW (FMUL, FADD and FXCH here are
/// exact). Generated x87 code raises host FPSR.IXC, and FPSR holds MXCSR's flags while
/// generated code runs (translate.rs fpsr_to_mxcsr).
#[test]
#[ignore = "x87 inexact sets MXCSR.PE in the JIT (base issue, x86-emulator.md 10.47)"]
fn x87_inexact_leaves_mxcsr() {
    let _g = testkit::lock();
    for cw in [0x27f, 0x37f] {
        for op in [
            "fdivrp",
            "fmulp",
            "faddp",
            "fsqrt; fstp %st(1)",
            "fdivrp; frndint",
            "fxch; fstp %st(1)",
            "fdivrp; fld %st; fstps 0x420(%rbx)",
        ] {
            let src = format!(
                "movl ${cw},0x404(%rbx); fldcw 0x404(%rbx); mov $5,%ecx; \
                 1: movl $3,0x408(%rbx); fildl 0x408(%rbx); movl $7,0x408(%rbx); \
                 fildl 0x408(%rbx); {op}; fld %st; fstpl 0x410(%rbx); fistpl 0x418(%rbx); dec %ecx; \
                 jnz 1b; fldl 0x410(%rbx); fistpl 0x41c(%rbx)"
            );
            let code = assemble(&src, false);
            let data = vec![0u8; 0x1000];
            let w = testkit::window();
            let mut s = Snap {
                rflags: 0x202,
                mxcsr: 0x1f80,
                ..Snap::default()
            };
            s.gpr[3] = w.data;
            s.gpr[4] = w.data + 0x8000;
            let case = Case {
                name: "x87_inexact",
                code: &code,
                data: &data,
                snap: s,
                flag_mask: 0,
            };
            let (si, di) =
                testkit::run_emulated(&case, Mode::Interp, Config::default()).expect("run");
            let (sj, dj) = testkit::run_emulated(&case, Mode::Jit, Config::default()).expect("run");
            assert_eq!(si.mxcsr, 0x1f80, "[{cw:#x} {op}] interpreter");
            assert_eq!(sj.mxcsr & 0xffff, si.mxcsr & 0xffff, "[{cw:#x} {op}] JIT");
            assert_eq!(dj[0x410..0x420], di[0x410..0x420], "[{cw:#x} {op}] results");
        }
    }
}

#[test]
fn callee_patches_its_callers_continuation_i386() {
    if testkit::skip_i386() {
        return;
    }
    callee_patches(true);
}

#[test]
fn callee_patches_its_callers_continuation_x64() {
    callee_patches(false);
}

static SAFE_CALLS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// The guest's loop counter (data+0x400) when the suspension was taken.
static SAFE_AT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// SAFE_POINT: take the request (as the host's suspend would), note the loop's count, go on.
extern "C" fn safe_point(cpu: *mut vmmate_x86::CpuState) -> u64 {
    SAFE_CALLS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    // SAFETY: the running thread's own state; the data window is mapped for the process.
    unsafe {
        let n = std::ptr::read_volatile((testkit::window().data + 0x400) as *const u32);
        SAFE_AT.store(n as u64, std::sync::atomic::Ordering::SeqCst);
        (*cpu).set_pending_byte(0, 0);
    }
    0
}

/// `zone_links`: an x87 loop whose blocks link inside the zone still passes a safe point (its
/// back edges enter through the checked stub, which leaves the zone before it exits): a
/// suspension requested from another thread while the loop runs is taken at the loop head,
/// and the run ends as one without the lever and without the suspension.
#[test]
fn zone_links_loop_takes_a_suspension() {
    use std::sync::atomic::Ordering::SeqCst;
    fault::install_guest_faults();
    let _g = testkit::lock();
    let iters = 3_000_000u64;
    let code = assemble(&source("x87lp", false), false);
    let data = vec![0u8; 0x1000];
    let w = testkit::window();
    let mut s = Snap {
        rflags: 0x202,
        mxcsr: 0x1f80,
        ..Snap::default()
    };
    s.gpr[1] = iters;
    s.gpr[3] = w.data;
    s.gpr[4] = w.data + 0x8000;
    let case = Case {
        name: "zone_suspend",
        code: &code,
        data: &data,
        snap: s,
        flag_mask: 0,
    };
    let want = testkit::run_emulated(&case, Mode::Jit, Config::default()).expect("run");
    SAFE_CALLS.store(0, SeqCst);
    vmmate_x86::jit::SAFE_POINT.store(safe_point as *const () as usize, SeqCst);
    let mut kicker = None;
    let cfg = with_levers("zone_links");
    let mut emu = vmmate_x86::Emulator::with_config(Mode::Jit, cfg);
    let got = testkit::run_emulated_on(&mut emu, true, &case, Mode::Jit, cfg, |cpu| {
        let (cpu, counter) = (cpu as *mut vmmate_x86::CpuState as usize, w.data + 0x400);
        kicker = Some(std::thread::spawn(move || {
            // (once the loop has run a thousand rounds: the guest counts down at data+0x400)
            let t0 = std::time::Instant::now();
            let count = || {
                // SAFETY: the data window, mapped for the life of the process; read only.
                unsafe { std::ptr::read_volatile(counter as *const u32) as u64 }
            };
            while !(1..=iters - 1000).contains(&count()) {
                assert!(t0.elapsed().as_secs() < 60, "the loop never started");
                std::thread::yield_now();
            }
            // SAFETY: the state slot outlives the run (testkit::run_on); byte 0 of pending
            // takes single-byte stores from other threads (CpuState::kick).
            unsafe { (*(cpu as *mut vmmate_x86::CpuState)).set_pending_byte(0, 1) };
        }));
    });
    vmmate_x86::jit::SAFE_POINT.store(0, SeqCst);
    kicker.expect("kicker").join().expect("kicker");
    let got = got.expect("run");
    let d = testkit::diff(&want, &got, 0);
    assert!(d.is_empty(), "{d}");
    assert_eq!(SAFE_CALLS.load(SeqCst), 1);
    // (taken while the loop ran, a few rounds after the request, not at its end)
    let at = SAFE_AT.load(SeqCst);
    assert!(
        (iters / 2..=iters - 1000).contains(&at),
        "suspension taken at count {at}"
    );
}

/// One kernel in a loop of `CF_BENCH_ITERS` iterations (`CF_BENCH_KERNEL`, `CF_BENCH_BITS` 32
/// or 64, `CF_BENCH_LEVERS`), for qemu's TCG plugin counts: the per-iteration host
/// instructions and loads are the difference of two runs (scripts/x86-linux-jit-tests.py
/// --cf-bench). Prints the result, which must not depend on the levers, and the dispatcher
/// counters.
#[test]
#[ignore]
fn cf_bench() {
    let env = |k: &str, d: &str| std::env::var(k).unwrap_or_else(|_| d.to_string());
    let iters: u64 = env("CF_BENCH_ITERS", "1000")
        .parse()
        .expect("CF_BENCH_ITERS");
    let kernel = env("CF_BENCH_KERNEL", "leaf");
    let bits32 = env("CF_BENCH_BITS", "32") == "32";
    if bits32 && testkit::skip_i386() {
        return;
    }
    let levers = env("CF_BENCH_LEVERS", "");
    fault::install_guest_faults();
    let _g = testkit::lock();
    let (s, _, st) = run(&kernel, bits32, iters, Mode::Jit, with_levers(&levers));
    let st = st.expect("jit stats");
    {
        use std::sync::atomic::Ordering::Relaxed;
        eprintln!(
            "cf_bench x87_f64 runs {} rollbacks {} skips {}",
            jit::X87_F64_RUNS.load(Relaxed),
            jit::X87_F64_ROLLBACKS.load(Relaxed),
            jit::X87_F64_SKIPS.load(Relaxed)
        );
    }
    eprintln!(
        "cf_bench {kernel} bits {} iters {iters} levers [{levers}]: result {:#x} dispatches {} exit_dispatch {} exit_link {} blocks {} ic_fills {} ic_off {} regions {}",
        if bits32 { 32 } else { 64 },
        s.gpr[2],
        st.dispatches,
        st.exit_dispatch,
        st.exit_link,
        st.blocks,
        st.ic_fills,
        st.ic_off,
        jit::tier2_stats().regions
    );
    if std::env::var_os("CF_BENCH_T2LOG").is_some() {
        for l in jit::tier2_log() {
            eprintln!("t2: {l}");
        }
    }
}

/// `ycache_loop` places the slab kernel's loop with a head holding upper-half copies (and
/// without the lever, no block gets one).
#[test]
fn ycache_loop_takes_the_head() {
    use std::sync::atomic::Ordering::Relaxed;
    use vmmate_x86::jit::YCACHE_LOOP_HEADS;
    fault::install_guest_faults();
    let _g = testkit::lock();
    let forced = std::env::var("VMMATE_X86_LEVERS_FORCE").is_ok_and(|v| {
        Config::default()
            .with_levers(&v)
            .is_some_and(|c| c.ycache_loop)
    });
    if !forced {
        let h0 = YCACHE_LOOP_HEADS.load(Relaxed);
        run("slab", false, 37, Mode::Jit, Config::default());
        assert_eq!(
            YCACHE_LOOP_HEADS.load(Relaxed),
            h0,
            "a head without the lever"
        );
    }
    let h0 = YCACHE_LOOP_HEADS.load(Relaxed);
    run("slab", false, 37, Mode::Jit, with_levers("ycache_loop"));
    assert!(YCACHE_LOOP_HEADS.load(Relaxed) > h0, "no loop head");
}

static PENDING_CALLS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
static PENDING_RCX: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// SAFE_POINT: the first request takes the loop count and changes YMM2's upper half (as a
/// SetThreadContext while suspended would), then lets the thread go on.
extern "C" fn change_ymm2(cpu: *mut vmmate_x86::CpuState) -> u64 {
    use std::sync::atomic::Ordering::SeqCst;
    // SAFETY: the running thread's own state, at a safe point.
    let c = unsafe { &mut *cpu };
    if PENDING_CALLS.fetch_add(1, SeqCst) == 0 {
        PENDING_RCX.store(c.gpr[1], SeqCst);
        c.ymmh[2] = [0x4000_0000_4000_0000; 2];
    }
    c.set_pending_byte(0, 0);
    0
}

/// A suspend request arriving in the middle of an AVX self-loop is taken at the loop head's
/// own check (`ycache_loop`; the entry's check runs once per entry), the state changed there
/// is what the rest of the loop reads (the entry's preamble loads the copies again), and the
/// run ends as it does without the lever.
#[test]
fn ycache_loop_pending_mid_loop() {
    use std::sync::atomic::{AtomicU8, Ordering::SeqCst};
    use vmmate_x86::{CpuState, Emulator, jit::SAFE_POINT};
    fault::install_guest_faults();
    let _g = testkit::lock();
    let code = assemble(
        "1: vaddps %ymm2,%ymm0,%ymm3; vmulps %ymm2,%ymm1,%ymm4; dec %rcx; jnz 1b; nop",
        false,
    );
    let w = testkit::window();
    // SAFETY: the window is ours while the testkit lock is held.
    unsafe {
        std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_LIMIT);
        std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
    }
    let one = |cfg: Config| -> (CpuState, u64) {
        let mut n = 4_000_000u64;
        loop {
            let mut emu = Emulator::with_config(Mode::Jit, cfg);
            emu.add_exit(w.code + code.len() as u64);
            let mut cpu = CpuState::new();
            cpu.rip = w.code;
            cpu.gpr[1] = n;
            cpu.gpr[4] = w.data + 0x8000;
            cpu.ymmh[0] = [0x3f80_0000_3f80_0000; 2];
            cpu.ymmh[1] = [0x3fc0_0000_3fc0_0000; 2];
            cpu.ymmh[2] = [0x3f00_0000_3f00_0000; 2];
            PENDING_CALLS.store(0, SeqCst);
            SAFE_POINT.store(change_ymm2 as *const () as usize, SeqCst);
            let byte0 = (&raw mut cpu.pending) as usize;
            let t = std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(30));
                // SAFETY: byte 0 of the running thread's pending word, which outlives the
                // run (joined below); written as a single byte, as suspend requests are.
                unsafe { (*(byte0 as *const AtomicU8)).store(1, SeqCst) };
            });
            // SAFETY: code and stack live in the window.
            let exit = unsafe { emu.run(&mut cpu) };
            t.join().unwrap();
            SAFE_POINT.store(0, SeqCst);
            assert_eq!(exit, vmmate_x86::Exit::Boundary(w.code + code.len() as u64));
            let mid = PENDING_RCX.load(SeqCst);
            if PENDING_CALLS.load(SeqCst) == 1 && mid > 1 && mid < n {
                return (cpu, mid);
            }
            assert!(n < 1 << 30, "no request landed mid-loop");
            n *= 4;
        }
    };
    let (on, mid) = one(with_levers("ycache_loop"));
    assert!(mid > 1, "{mid}");
    // 1.0 + 2.0 and 1.5 * 2.0: the loop read the changed upper half
    assert_eq!(on.ymmh[3], [0x4040_0000_4040_0000; 2]);
    assert_eq!(on.ymmh[4], [0x4040_0000_4040_0000; 2]);
    let (off, _) = one(Config::default());
    assert_eq!(on.gpr, off.gpr);
    assert_eq!(on.xmm, off.xmm);
    assert_eq!(on.ymmh, off.ymmh);
    assert_eq!(on.rip, off.rip);
}

/// Run `case` in `mode` under `cfg` with its JIT counters.
fn run_case(
    case: &Case,
    bits32: bool,
    mode: Mode,
    cfg: Config,
) -> (Snap, Option<vmmate_x86::jit::Stats>) {
    if bits32 {
        let (s, _) = testkit::run_emulated32(case, mode, cfg).expect("run");
        (s, testkit::last_stats())
    } else {
        let mut emu = vmmate_x86::Emulator::with_config(mode, cfg);
        let (s, _) =
            testkit::run_emulated_on(&mut emu, true, case, mode, cfg, |_| {}).expect("run");
        (s, emu.jit_stats())
    }
}

/// What a kernel's indirect branches cost per iteration: (table probes, indirect-stub
/// entries, inline-cache hits, dispatcher entries), and the host bytes translated.
fn lookups(name: &str, bits32: bool, levers: &str, iters: u64) -> ([u64; 4], u64) {
    use jit::ic::{HITS, PROBES, STUB_PROBES};
    let cfg = Config {
        count_ind: true,
        ..with_levers(levers)
    };
    let c = [&PROBES, &STUB_PROBES, &HITS].map(|c| c.load(Ordering::SeqCst));
    let (_, _, st) = run(name, bits32, iters, Mode::Jit, cfg);
    let st = st.expect("jit stats");
    let d = [&PROBES, &STUB_PROBES, &HITS].map(|c| c.load(Ordering::SeqCst));
    (
        [
            d[0] - c[0],
            d[1] - c[1],
            d[2] - c[2],
            st.exit_dispatch + st.exit_link,
        ],
        st.host_bytes,
    )
}

/// The inline caches' metric (x86-emulator.md 10.48, U1a): dispatcher entries plus indirect
/// lookups (inline table probes and indirect-stub entries) per iteration of the indirect-branch
/// kernels, without and with the caches; the code they translate to. A one-target site (vcall)
/// makes no lookup, a two-target one (poly) one every other iteration, a four-way switch three
/// in four; at least 50 % fewer over the kernels. Counted with `Config::count_ind`, so qemu's
/// TCG plugins are not needed: the differences of a short and a long run.
#[test]
fn ic_halves_the_indirect_lookups() {
    if forced_ic() {
        return;
    }
    fault::install_guest_faults();
    let _g = testkit::lock();
    let (lo, hi) = (40u64, 140u64);
    let mut sum = [0u64; 2];
    let mut bytes = [0u64; 2];
    for &bits32 in testkit::guest_widths() {
        for k in ["vcall", "poly", "ithunk", "switch", "leaf", "chain"] {
            let mut row = Vec::new();
            for (n, levers) in ["", "ic"].iter().enumerate() {
                let (a, b0) = lookups(k, bits32, levers, lo);
                let (b, b1) = lookups(k, bits32, levers, hi);
                let per: Vec<u64> = (0..4).map(|i| b[i] - a[i]).collect();
                assert_eq!(b0, b1, "{k}: the code translated depends on the iterations");
                // (the dispatcher is never entered in the loop)
                assert_eq!(per[3], 0, "{k} [{levers}]: dispatcher entries {per:?}");
                let lookups = per[0] + per[1] + per[3];
                sum[n] += lookups;
                bytes[n] += b1;
                row.push((lookups, per[2], b1));
            }
            let want = match k {
                "vcall" => [hi - lo, 0],
                "poly" => [hi - lo, (hi - lo) / 2],
                "ithunk" => [hi - lo, 0],
                // (an indexed operand, a jump table: no cache)
                "switch" => [hi - lo, hi - lo],
                _ => [0, 0],
            };
            eprintln!(
                "ic {}/{k}: lookups per {} iterations {} -> {} (hits {}), host bytes {} -> {}",
                if bits32 { 32 } else { 64 },
                hi - lo,
                row[0].0,
                row[1].0,
                row[1].1,
                row[0].2,
                row[1].2
            );
            assert_eq!(
                [row[0].0, row[1].0],
                want,
                "{k}: lookups without and with the caches"
            );
            if k != "switch" {
                assert_eq!(
                    row[1].0 + row[1].1,
                    want[0],
                    "{k}: every lookup a cache does not make is a hit"
                );
            }
        }
    }
    eprintln!(
        "ic: lookups {} -> {} ({:.0} % fewer), host bytes {} -> {} ({:+.1} %)",
        sum[0],
        sum[1],
        100.0 - 100.0 * sum[1] as f64 / sum[0] as f64,
        bytes[0],
        bytes[1],
        100.0 * bytes[1] as f64 / bytes[0] as f64 - 100.0
    );
    assert!(
        2 * sum[1] <= sum[0],
        "fewer than half the lookups gone: {sum:?}"
    );
}

/// A caller writes the code of the function it calls through a register (`call *%esi` /
/// `call *%rsi`) once the call's inline cache is filled and linked: the write drops the
/// callee's translation, which restores the cache's slot to its link request, and the next calls
/// run the new code (the literal keeps the target; the slot is linked to the new translation).
/// The callee lives 32 KiB further on (two 16 KiB host pages), and the code after it on the next
/// 16 KiB page: the loop's look-ahead reads the flag writer at `7:`, and a block whose
/// look-ahead read bytes of the written page goes with the write (`Block::ahead`), its cache too.
fn ic_callee_rewritten(bits32: bool) {
    let forced = forced_ic();
    fault::install_guest_faults();
    let _g = testkit::lock();
    let src = if bits32 {
        "call 9f; 9: pop %edi; lea (Lf-9b)(%edi),%esi; mov $5,%ecx; xor %edx,%edx; \
         1: cmp $3,%ecx; jne 2f; movb $12,(Lf+1-9b)(%edi); 2: call *%esi; add %eax,%edx; dec %ecx; \
         jnz 1b; jmp 7f; .p2align 15; Lf: mov $1,%eax; ret; .p2align 14; 7: xor %eax,%eax"
    } else {
        "lea Lf(%rip),%rsi; mov $5,%ecx; xor %edx,%edx; \
         1: cmp $3,%ecx; jne 2f; movb $12,(Lf+1)(%rip); 2: call *%rsi; add %eax,%edx; dec %ecx; \
         jnz 1b; jmp 7f; .p2align 15; Lf: mov $1,%eax; ret; .p2align 14; 7: xor %eax,%eax"
    };
    let code = assemble(src, bits32);
    let data = vec![0u8; 0x1000];
    let w = if bits32 {
        testkit::window32()
    } else {
        testkit::window()
    };
    let mut s = Snap {
        rflags: 0x202,
        mxcsr: 0x1f80,
        ..Snap::default()
    };
    s.gpr[3] = w.data;
    s.gpr[4] = w.data + 0x8000;
    let case = Case {
        name: "ic_callee_rewritten",
        code: &code,
        data: &data,
        snap: s,
        flag_mask: 0,
    };
    let (si, _) = run_case(&case, bits32, Mode::Interp, Config::default());
    assert_eq!(si.gpr[2], 1 + 1 + 12 + 12 + 12);
    for &levers in COMBOS {
        let (sj, st) = run_case(&case, bits32, Mode::Jit, with_levers(levers));
        assert_eq!(sj.gpr[2], si.gpr[2], "[{levers}]");
        let st = st.expect("jit stats");
        if with_levers(levers).ic_calls {
            assert_eq!((st.ic_fills, st.ic_off), (1, 0), "[{levers}]: {st:?}");
        } else if !forced {
            assert_eq!(st.ic_fills, 0, "[{levers}]");
        }
    }
}

#[test]
fn ic_callee_rewritten_i386() {
    if testkit::skip_i386() {
        return;
    }
    ic_callee_rewritten(true);
}

#[test]
fn ic_callee_rewritten_x64() {
    ic_callee_rewritten(false);
}

/// Another thread rewrites a function this one calls through an inline cache that is filled and
/// linked, while this one waits in another function: its next call through the cache runs the
/// new code. The waits are linked direct calls and the loop's edges are linked by the write, so
/// nothing between the write and the call passes the dispatcher: only the restored slot sends the
/// call to the new translation (x86-emulator.md 10.48).
fn other_thread_rewrites_ic_target(levers: &str) {
    use std::sync::atomic::{AtomicU32, AtomicU64};
    fault::install_guest_faults();
    jit::smc::enable();
    let _g = testkit::lock();
    let code = assemble(
        "lea Lf(%rip),%rsi; mov $5,%ecx; xor %edx,%edx; 1: call *%rsi; add %eax,%edx; \
         call Lwait; dec %ecx; jnz 1b; jmp 7f; .p2align 15; Lf: mov $1,%eax; ret; \
         .p2align 15; Lwait: mov %ecx,(%rbx); 2: cmp 4(%rbx),%ecx; jne 2b; ret; 7: nop",
        false,
    );
    let lf = 1 << 15;
    assert_eq!(&code[lf..lf + 5], &[0xb8, 1, 0, 0, 0], "Lf's MOV");
    let end = code.len() as u64;
    let len = 1 << 17;
    // SAFETY: a fresh private mapping for the guest code, unmapped below.
    let base = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            len,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    };
    assert_ne!(base, libc::MAP_FAILED);
    let base = base as u64;
    // SAFETY: inside the fresh mapping.
    unsafe { std::ptr::copy_nonoverlapping(code.as_ptr(), base as *mut u8, code.len()) };
    let flags: &'static [AtomicU32; 2] =
        Box::leak(Box::new([AtomicU32::new(0), AtomicU32::new(0)]));
    let edx = AtomicU64::new(0);
    let fills = AtomicU64::new(0);
    let cfg = with_levers(levers);
    std::thread::scope(|s| {
        s.spawn(|| {
            let mut emu = vmmate_x86::Emulator::with_config(Mode::Jit, cfg);
            emu.add_exit(base + end);
            let mut stack = vec![0u64; 512];
            let mut cpu = vmmate_x86::CpuState::new();
            cpu.rip = base;
            cpu.gpr[3] = flags.as_ptr() as u64;
            cpu.gpr[4] = stack.as_mut_ptr() as u64 + 8 * 500;
            // SAFETY: the code, the flags and the stack are ours and live until the join.
            let e = unsafe { emu.run(&mut cpu) };
            assert_eq!(e, vmmate_x86::Exit::Boundary(base + end));
            edx.store(cpu.gpr[2], Ordering::SeqCst);
            fills.store(emu.jit_stats().map_or(0, |s| s.ic_fills), Ordering::SeqCst);
        });
        for round in (1..=5).rev() {
            while flags[0].load(Ordering::SeqCst) != round {
                std::thread::yield_now();
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
            if round == 3 {
                // SAFETY: Lf's immediate in our mapping (the write faults on the tracked page
                // and drops Lf's translation first).
                unsafe { std::ptr::write_volatile((base + lf as u64 + 1) as *mut u8, 12) };
            }
            flags[1].store(round, Ordering::SeqCst);
        }
    });
    // SAFETY: our mapping, no thread runs there any more.
    unsafe { libc::munmap(base as *mut libc::c_void, len) };
    // three rounds with the old code, then two with the new one
    assert_eq!(
        edx.load(Ordering::SeqCst),
        1 + 1 + 1 + 12 + 12,
        "[{levers}]"
    );
    // (the gate's tier-2 pass: the region calls Lf inline, so no cache is filled)
    if cfg.ic_calls && std::env::var_os("TIER2_PASS").is_none() {
        assert_eq!(fills.load(Ordering::SeqCst), 1, "[{levers}]");
    }
}

#[test]
fn other_thread_rewrites_an_inline_cache_target() {
    for levers in ["", "ic", "ic,call_cont", "every,ic"] {
        other_thread_rewrites_ic_target(levers);
    }
}

/// The code the inline caches add on real compiler output (x86-emulator.md 10.48: at most
/// 5 % more host code): every function of the x86-64 ELF files in `IC_GROWTH_ELF` (colon
/// separated; default this machine's libstdc++, libc and python3) translated block by block
/// from its start (a linear sweep through each function's bytes), without and with the caches.
/// Ignored: a measurement (Linux hosts with x86-64 libraries only).
#[test]
#[ignore]
fn ic_code_growth() {
    let files = std::env::var("IC_GROWTH_ELF").unwrap_or_else(|_| {
        "/usr/lib/x86_64-linux-gnu/libstdc++.so.6:/usr/lib/x86_64-linux-gnu/libc.so.6:/usr/bin/python3"
            .into()
    });
    let _g = testkit::lock();
    let (mut total, mut sites) = ([0usize; 2], 0usize);
    for path in files
        .split(':')
        .filter(|p| std::path::Path::new(p).exists())
    {
        let bytes = std::fs::read(path).expect("read");
        let funcs = elf_funcs(&bytes);
        // the file's bytes at an address of their own, readable (offset = address - base)
        let len = bytes.len().next_multiple_of(1 << 16);
        // SAFETY: a fresh anonymous mapping, leaked (the JIT's memos keep its addresses).
        let m = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len + (1 << 16),
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            )
        } as u64;
        // SAFETY: inside the mapping.
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), m as *mut u8, bytes.len()) };
        let mut file = [0usize; 2];
        for (n, levers) in ["", "ic"].iter().enumerate() {
            let mut jit = jit::Jit::new(with_levers(levers));
            for &(off, size) in &funcs {
                let (start, end) = (m + off, m + off + size);
                let mut at = start;
                while at < end {
                    let Some((b, ics, next)) = jit::test_translate_size(&mut jit, at) else {
                        break;
                    };
                    file[n] += b;
                    if n == 1 {
                        sites += ics;
                    }
                    if next <= at {
                        break;
                    }
                    at = next;
                }
            }
        }
        eprintln!(
            "ic_code_growth {path}: {} functions, host bytes {} -> {} ({:+.2} %)",
            funcs.len(),
            file[0],
            file[1],
            100.0 * file[1] as f64 / file[0] as f64 - 100.0
        );
        total = [total[0] + file[0], total[1] + file[1]];
    }
    eprintln!(
        "ic_code_growth: host bytes {} -> {} ({:+.2} %), {sites} inline caches",
        total[0],
        total[1],
        100.0 * total[1] as f64 / total[0] as f64 - 100.0
    );
}

/// (file offset, size) of the STT_FUNC symbols of an x86-64 ELF file's .symtab or .dynsym that
/// lie in its executable PT_LOAD segments.
fn elf_funcs(b: &[u8]) -> Vec<(u64, u64)> {
    let u16_ = |o: usize| u16::from_le_bytes([b[o], b[o + 1]]) as usize;
    let u32_ = |o: usize| u32::from_le_bytes(b[o..o + 4].try_into().unwrap()) as u64;
    let u64_ = |o: usize| u64::from_le_bytes(b[o..o + 8].try_into().unwrap());
    assert_eq!(&b[..4], b"\x7fELF");
    let (phoff, shoff) = (u64_(0x20) as usize, u64_(0x28) as usize);
    let (phn, shn) = (u16_(0x38), u16_(0x3c));
    // executable segments: (vaddr, file offset, file size)
    let segs: Vec<(u64, u64, u64)> = (0..phn)
        .map(|k| phoff + 56 * k)
        .filter(|&p| u32_(p) == 1 && u32_(p + 4) & 1 != 0)
        .map(|p| (u64_(p + 16), u64_(p + 8), u64_(p + 32)))
        .collect();
    let mut out = Vec::new();
    for k in 0..shn {
        let s = shoff + 64 * k;
        let ty = u32_(s + 4);
        if ty != 2 && ty != 11 {
            continue;
        }
        let (off, size, ent) = (
            u64_(s + 24) as usize,
            u64_(s + 32) as usize,
            u64_(s + 56) as usize,
        );
        for e in (off..off + size).step_by(ent.max(24)) {
            let (info, value, sz) = (b[e + 4], u64_(e + 8), u64_(e + 16));
            if info & 15 != 2 || sz == 0 {
                continue;
            }
            if let Some(&(va, fo, _)) = segs
                .iter()
                .find(|&&(va, _, fs)| value >= va && value + sz <= va + fs)
            {
                out.push((value - va + fo, sz));
            }
        }
    }
    out.sort();
    out.dedup();
    out
}
/// The gate's levers or ic pass forces the inline caches on in every Jit
/// (`VMMATE_X86_LEVERS_FORCE`): the tests that compare runs without and with them then compare
/// two runs with them, and say so instead.
fn forced_ic() -> bool {
    let forced = std::env::var("VMMATE_X86_LEVERS_FORCE").is_ok_and(|v| {
        Config::default()
            .with_levers(&v)
            .is_some_and(|c| c.ic_calls || c.ic_jumps)
    });
    if forced {
        eprintln!("inline caches forced on: the without-caches half does not exist here");
    }
    forced
}
/// A callee that writes its own code on every call from the fourth on (a self-patching stub), once
/// the cache holds it: each call through the cache then finds the slot unlinked and the target untranslated (dropped by the write), so after
/// `ic::TRIES` such requests the cache gives up (OFF) and the site's misses take the probe; the
/// run ends as in the interpreter. A jump site too (`jmp *%rsi` in a thunk). The exit's flag
/// writer at `7:` lies a 16 KiB page past the callee: a look-ahead that read it on the callee's
/// page would drop the call site's block, and its cache, with every write (`Block::ahead`).
#[test]
fn ic_gives_up_on_a_self_patching_target() {
    if forced_ic() {
        return;
    }
    fault::install_guest_faults();
    let _g = testkit::lock();
    for (what, site) in [("call", "call *%rsi"), ("jump", "call Lt")] {
        let src = format!(
            "lea Lf(%rip),%rsi; mov $9,%ecx; xor %edx,%edx; 1: {site}; add %eax,%edx; dec %ecx; \
             jnz 1b; jmp 7f; Lt: jmp *%rsi; .p2align 15; Lf: cmp $6,%ecx; ja 8f; movb $1,(Lg+1)(%rip); 8: Lg: mov $1,%eax; ret; \
             .p2align 14; 7: xor %eax,%eax"
        );
        let code = assemble(&src, false);
        let data = vec![0u8; 0x1000];
        let w = testkit::window();
        let mut s = Snap {
            rflags: 0x202,
            mxcsr: 0x1f80,
            ..Snap::default()
        };
        s.gpr[3] = w.data;
        s.gpr[4] = w.data + 0x8000;
        let case = Case {
            name: "ic_gives_up",
            code: &code,
            data: &data,
            snap: s,
            flag_mask: 0,
        };
        let (si, _) = run_case(&case, false, Mode::Interp, Config::default());
        assert_eq!(si.gpr[2], 9, "{what}");
        let (sj, st) = run_case(&case, false, Mode::Jit, with_levers("ic"));
        let st = st.expect("jit stats");
        assert_eq!(sj.gpr[2], 9, "{what}");
        assert_eq!((st.ic_fills, st.ic_off), (1, 1), "{what}: {st:?}");
    }
}

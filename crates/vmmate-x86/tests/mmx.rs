//! MMX conformance: snippets covering every MMX form (and the x87 aliasing: MMX state entry,
//! EMMS, x87 code before and after MMX code) run under Rosetta 2 (the oracle, or its golden
//! data `tests/golden/mmx*.txt`) and in the emulator: the interpreter and the JIT in each TSO
//! strategy. Every snippet loads MM0..MM7 from the input data first and ends with FXSAVE (the
//! tag byte, TOP and the eight 80-bit register images) and stores of MM0..MM7; the
//! FXSAVE fields the emulator does not model (FOP/FIP/FDP, MXCSR_MASK, the XMM and reserved
//! areas: XMM registers are compared as registers) are masked out.
//!
//! A random-stream test then runs generated MMX sequences (every translated and helper form,
//! register and memory operands) in all modes against the oracle, and the unit tests check
//! what Rosetta cannot: FEMMS, the decoder's i386 forms, the x87 shadow invariants.

use vmmate_x86::Mode;
use vmmate_x86::jit::{Config, Tso};
use vmmate_x86::state::fl;
use vmmate_x86::testkit::{self, Case, GoldenOracle, Rng};

const PROLOGUE: &str = "fninit; movq 0(%rsi),%mm0; movq 8(%rsi),%mm1; movq 16(%rsi),%mm2; \
    movq 24(%rsi),%mm3; movq 32(%rsi),%mm4; movq 40(%rsi),%mm5; movq 48(%rsi),%mm6; \
    movq 56(%rsi),%mm7";
/// FXSAVE at RDI + 0x100 (data + 0x500), then MM0..MM7 at RDI + 0..0x38.
const EPILOGUE: &str = "fxsave 0x100(%rdi); movq %mm0,0(%rdi); movq %mm1,8(%rdi); \
    movq %mm2,16(%rdi); movq %mm3,24(%rdi); movq %mm4,32(%rdi); movq %mm5,40(%rdi); \
    movq %mm6,48(%rdi); movq %mm7,56(%rdi)";
const FXSAVE_AT: usize = 0x500;

const SNIPPETS: &[(&str, &str)] = &[
    (
        "moves",
        "movd %eax,%mm0; movd %mm1,%ecx; movq %rdx,%mm2; movq %mm3,%r8; movd 0x40(%rsi),%mm4; \
         movd %mm5,0x80(%rdi); movq 0x48(%rsi),%mm6; movq %mm7,0x88(%rdi); movq %mm0,%mm1; \
         movntq %mm2,0x90(%rdi); movq2dq %mm3,%xmm0; movdq2q %xmm1,%mm4; movd %mm6,%r9d; \
         movq %mm6,%r10; movq %r11,%mm5; movd 0x44(%rsi),%mm3",
    ),
    (
        "add_sub",
        "paddb %mm1,%mm0; paddw %mm2,%mm1; paddd %mm3,%mm2; paddq %mm4,%mm3; psubb %mm5,%mm4; \
         psubw %mm6,%mm5; psubd %mm7,%mm6; psubq %mm0,%mm7; paddb 0x40(%rsi),%mm0; \
         paddq 0x48(%rsi),%mm1; psubd 0x50(%rsi),%mm2; psubq 0x58(%rsi),%mm3",
    ),
    (
        "saturating",
        "paddsb %mm1,%mm0; paddsw %mm2,%mm1; paddusb %mm3,%mm2; paddusw %mm4,%mm3; \
         psubsb %mm5,%mm4; psubsw %mm6,%mm5; psubusb %mm7,%mm6; psubusw %mm0,%mm7; \
         paddsw 0x40(%rsi),%mm0; psubusb 0x48(%rsi),%mm1",
    ),
    (
        "compare",
        "pcmpeqb %mm1,%mm0; pcmpeqw %mm2,%mm1; pcmpeqd %mm3,%mm2; pcmpgtb %mm4,%mm3; \
         pcmpgtw %mm5,%mm4; pcmpgtd %mm6,%mm5; pcmpeqb %mm7,%mm7; pcmpgtw 0x40(%rsi),%mm6; \
         movq %mm2,%mm3; pcmpeqd %mm2,%mm3",
    ),
    (
        "multiply",
        "pmullw %mm1,%mm0; pmulhw %mm2,%mm1; pmulhuw %mm3,%mm2; pmuludq %mm4,%mm3; \
         pmaddwd %mm5,%mm4; pmuludq 0x40(%rsi),%mm5; pmullw 0x48(%rsi),%mm6; \
         pmaddwd 0x50(%rsi),%mm7",
    ),
    (
        "logic",
        "pand %mm1,%mm0; pandn %mm2,%mm1; por %mm3,%mm2; pxor %mm4,%mm3; pxor %mm5,%mm5; \
         pand 0x40(%rsi),%mm4; pandn 0x48(%rsi),%mm6; por 0x50(%rsi),%mm7",
    ),
    (
        "unpack",
        "punpcklbw %mm1,%mm0; punpcklwd %mm2,%mm1; punpckldq %mm3,%mm2; punpckhbw %mm4,%mm3; \
         punpckhwd %mm5,%mm4; punpckhdq %mm6,%mm5; punpcklbw 0x40(%rsi),%mm6; \
         punpckhdq 0x48(%rsi),%mm7; punpckldq 0x7c(%rsi),%mm0",
    ),
    (
        "pack",
        "packsswb %mm1,%mm0; packssdw %mm2,%mm1; packuswb %mm3,%mm2; packsswb %mm3,%mm3; \
         packssdw 0x40(%rsi),%mm4; packuswb 0x48(%rsi),%mm5",
    ),
    (
        "shift_imm",
        "psllw $3,%mm0; pslld $17,%mm1; psllq $33,%mm2; psrlw $15,%mm3; psrld $1,%mm4; \
         psrlq $63,%mm5; psraw $9,%mm6; psrad $31,%mm7; psllw $16,%mm0; psrlq $64,%mm1; \
         psrad $200,%mm2; psraw $16,%mm3; psllq $0,%mm4; pslld $32,%mm5",
    ),
    (
        "shift_reg",
        "movd %eax,%mm7; psllw %mm7,%mm0; psrlw %mm7,%mm1; psraw %mm7,%mm2; pslld %mm7,%mm3; \
         psrld %mm7,%mm4; psrad %mm7,%mm5; psllq %mm7,%mm6; psrlq 0x40(%rsi),%mm0; \
         psllq 0x48(%rsi),%mm1; mov $5,%ecx; movd %ecx,%mm6; psrlq %mm6,%mm2; psllq %mm6,%mm3; \
         psraw %mm6,%mm4; psrld %mm6,%mm5; mov $64,%ecx; movd %ecx,%mm6; psrlq %mm6,%mm7; \
         mov $40,%ecx; movd %ecx,%mm6; psllq %mm6,%mm0",
    ),
    (
        "sse_integer",
        "pavgb %mm1,%mm0; pavgw %mm2,%mm1; pminub %mm3,%mm2; pmaxub %mm4,%mm3; pminsw %mm5,%mm4; \
         pmaxsw %mm6,%mm5; psadbw %mm7,%mm6; pshufw $0x1b,%mm0,%mm7; pshufw $0xe4,0x40(%rsi),%mm0; \
         pinsrw $2,%eax,%mm1; pinsrw $3,0x48(%rsi),%mm2; pextrw $1,%mm3,%ecx; pmovmskb %mm4,%edx; \
         pextrw $3,%mm5,%r8d; pmovmskb %mm7,%r9d; pavgb 0x50(%rsi),%mm3; psadbw 0x58(%rsi),%mm4",
    ),
    (
        "ssse3",
        "pshufb %mm1,%mm0; phaddw %mm2,%mm1; phaddd %mm3,%mm2; phaddsw %mm4,%mm3; \
         phsubw %mm5,%mm4; phsubd %mm6,%mm5; phsubsw %mm7,%mm6; pmaddubsw %mm0,%mm7; \
         pmulhrsw %mm1,%mm0; psignb %mm2,%mm1; psignw %mm3,%mm2; psignd %mm4,%mm3; \
         pabsb %mm5,%mm4; pabsw %mm6,%mm5; pabsd %mm7,%mm6; palignr $3,%mm0,%mm7; \
         palignr $9,%mm1,%mm0; palignr $17,%mm2,%mm1; pshufb 0x40(%rsi),%mm2; \
         palignr $5,0x48(%rsi),%mm3",
    ),
    (
        "convert",
        "cvtpi2ps %mm0,%xmm0; cvtpi2ps 0x40(%rsi),%xmm1; cvtpi2pd %mm1,%xmm2; \
         cvtpi2pd 0x48(%rsi),%xmm3; cvtps2pi %xmm4,%mm2; cvttps2pi %xmm5,%mm3; \
         cvtpd2pi %xmm6,%mm4; cvttpd2pi %xmm7,%mm5; cvtps2pi 0x50(%rsi),%mm6; \
         cvttpd2pi 0x60(%rsi),%mm7; stmxcsr 0x80(%rdi)",
    ),
    (
        "convert_small",
        "mov $0x40490fdb,%eax; movd %eax,%xmm8; movd %eax,%mm0; cvtps2pi %xmm8,%mm1; \
         cvttps2pi %xmm8,%mm2; mov $-7,%ecx; movd %ecx,%mm3; cvtpi2ps %mm3,%xmm9; \
         cvtpi2pd %mm3,%xmm10; mov $0x7fffffff,%edx; movd %edx,%mm4; cvtpi2ps %mm4,%xmm11; \
         stmxcsr 0x80(%rdi)",
    ),
    (
        "maskmovq",
        "lea 0x200(%rdi),%rdi; maskmovq %mm1,%mm0; maskmovq %mm3,%mm2; lea -0x200(%rdi),%rdi",
    ),
    ("emms", "paddw %mm1,%mm0; emms"),
    (
        "loop",
        "mov $5,%ecx; 1: paddw %mm1,%mm0; pmuludq %mm2,%mm3; psrlq $7,%mm3; movd %mm3,%eax; \
         add %eax,%edx; pxor %mm0,%mm4; dec %ecx; jnz 1b",
    ),
    (
        // A 32-bit-style bignum multiply-accumulate loop in MMX as x86-64 code
        "bn_mul_add",
        "mov $4,%ecx; lea 0x40(%rsi),%r8; lea 0x80(%rdi),%r9; movd %ecx,%mm0; pxor %mm1,%mm1; \
         movd 0x60(%rsi),%mm0; 1: movd (%r8),%mm2; pmuludq %mm0,%mm2; movd (%r9),%mm3; \
         paddq %mm3,%mm1; paddq %mm2,%mm1; movd %mm1,(%r9); psrlq $32,%mm1; lea 4(%r8),%r8; \
         lea 4(%r9),%r9; dec %ecx; jnz 1b; movd %mm1,%eax",
    ),
];

fn modes() -> Vec<(&'static str, Mode, Config)> {
    vec![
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
            "jit-tso-fence",
            Mode::Jit,
            Config {
                tso: Tso::Fence,
                ..Config::default()
            },
        ),
        (
            "jit-avxq",
            Mode::Jit,
            Config {
                avxq: vmmate_x86::jit::AVXQ_ALL,
                ..Config::default()
            },
        ),
        // XPERF-MMXLAZY (Config::mmx_lazy): the doubles of MMX writes left to their readers
        (
            "jit-mmxlazy",
            Mode::Jit,
            Config {
                mmx_lazy: true,
                ..Config::default()
            },
        ),
        // (with the engine's x87 levers: carried runs, the stack cache, the screened and f64
        // runs, whose entry guards see MMX state's kept values)
        (
            "jit-mmxlazy-engine",
            Mode::Jit,
            Config {
                mmx_lazy: true,
                avxq: vmmate_x86::jit::AVXQ_ALL,
                x87_carry: true,
                x87_pe_sticky: true,
                x87_vcache: true,
                x87_screen_run: true,
                x87_f64: true,
                ..Config::default().with_levers("every").expect("every")
            },
        ),
        // OPT-X64 MMXV (Config::mmxv): MMX copies in the pool registers, alone (eager
        // doubles), with the AVXQ forms and lazy doubles, and with the engine's levers and the
        // pool's YMM ones (YWB, the self-loop cache)
        (
            "jit-mmxv",
            Mode::Jit,
            Config {
                mmxv: true,
                ..Config::default()
            },
        ),
        (
            "jit-mmxv-avxq",
            Mode::Jit,
            Config {
                mmxv: true,
                mmx_lazy: true,
                avxq: vmmate_x86::jit::AVXQ_ALL,
                ..Config::default()
            },
        ),
        // OPT-X64 MMXWB (Config::mmxwb): MMX writes kept unstored, eager and lazy doubles, and
        // with the engine's levers
        (
            "jit-mmxwb",
            Mode::Jit,
            Config {
                mmxv: true,
                mmxwb: true,
                avxq: vmmate_x86::jit::AVXQ_ALL,
                ..Config::default()
            },
        ),
        (
            "jit-mmxwb-engine",
            Mode::Jit,
            Config {
                mmxv: true,
                mmxwb: true,
                mmx_lazy: true,
                avxq: vmmate_x86::jit::AVXQ_ALL,
                ywb: true,
                ycache_loop: true,
                x87_carry: true,
                x87_pe_sticky: true,
                x87_vcache: true,
                x87_screen_run: true,
                x87_f64: true,
                ..Config::default().with_levers("every").expect("every")
            },
        ),
        // OPT-X64 MMXWARM (Config::mmx_warm): MMX self-loops' back edges past the run
        // prologue, alone and with the engine's levers, MMXV and MMXWB
        (
            "jit-mmxwarm",
            Mode::Jit,
            Config {
                mmx_warm: true,
                mmx_lazy: true,
                ..Config::default()
            },
        ),
        (
            "jit-mmxwarm-engine",
            Mode::Jit,
            Config {
                mmx_warm: true,
                mmxv: true,
                mmxwb: true,
                mmx_lazy: true,
                avxq: vmmate_x86::jit::AVXQ_ALL,
                ywb: true,
                ycache_loop: true,
                x87_carry: true,
                x87_pe_sticky: true,
                x87_vcache: true,
                x87_screen_run: true,
                x87_f64: true,
                ..Config::default().with_levers("every").expect("every")
            },
        ),
        // OPT-X64 MMXR (Config::mmxr): unstored MMX values across forms that may raise, alone
        // and with the engine's levers, YWB and MMXWARM
        (
            "jit-mmxr",
            Mode::Jit,
            Config {
                mmxv: true,
                mmxwb: true,
                mmxr: true,
                mmx_lazy: true,
                statemap: true,
                ..Config::default()
            },
        ),
        (
            "jit-mmxr-engine",
            Mode::Jit,
            Config {
                mmxv: true,
                mmxwb: true,
                mmxr: true,
                mmx_warm: true,
                mmx_lazy: true,
                statemap: true,
                avxq: vmmate_x86::jit::AVXQ_ALL,
                ywb: true,
                ycache_loop: true,
                x87_carry: true,
                x87_pe_sticky: true,
                x87_vcache: true,
                x87_screen_run: true,
                x87_f64: true,
                ..Config::default().with_levers("every").expect("every")
            },
        ),
        // (OPT-X64 MMXR in region translations and function units, which keep the forms'
        // other paths: a region's forks, a unit's inlined leaf)
        (
            "jit-mmxr-region",
            Mode::Jit,
            Config {
                mmxv: true,
                mmxwb: true,
                mmxr: true,
                mmx_warm: true,
                mmx_lazy: true,
                statemap: true,
                region_max: vmmate_x86::jit::REGION_DEFAULT,
                ..Config::default()
            },
        ),
        (
            "jit-mmxr-unit",
            Mode::Jit,
            Config {
                mmxv: true,
                mmxwb: true,
                mmxr: true,
                mmx_warm: true,
                mmx_lazy: true,
                statemap: true,
                unit_cap: vmmate_x86::jit::UNIT_CAP_DEFAULT,
                ..Config::default()
            },
        ),
        // (the engine's set since the OPT-X64 default flip: every MMX lever with the NZCV
        // carrier, YWB and the x87 levers)
        (
            "jit-mmx-engine-carrier",
            Mode::Jit,
            Config {
                mmxv: true,
                mmxwb: true,
                mmxr: true,
                mmx_warm: true,
                mmx_lazy: true,
                statemap: true,
                nzcv_carrier: true,
                avxq: vmmate_x86::jit::AVXQ_ALL,
                ywb: true,
                ycache_loop: true,
                x87_carry: true,
                x87_pe_sticky: true,
                x87_vcache: true,
                x87_screen_run: true,
                x87_f64: true,
                ..Config::default().with_levers("every").expect("every")
            },
        ),
        // (OPT-X64 MMXLOOP: warm heads keeping the MMX copies, alone and in the engine's set)
        (
            "jit-mmx-loop",
            Mode::Jit,
            Config {
                mmxv: true,
                mmxwb: true,
                mmxr: true,
                mmx_warm: true,
                mmx_loop: true,
                mmx_lazy: true,
                statemap: true,
                ..Config::default()
            },
        ),
        (
            "jit-mmx-loop-carrier",
            Mode::Jit,
            Config {
                mmxv: true,
                mmxwb: true,
                mmxr: true,
                mmx_warm: true,
                mmx_loop: true,
                mmx_lazy: true,
                statemap: true,
                nzcv_carrier: true,
                avxq: vmmate_x86::jit::AVXQ_ALL,
                ywb: true,
                ycache_loop: true,
                ..Config::default().with_levers("every").expect("every")
            },
        ),
        // (OPT-X64 S1 VRA: MMX pool and mmx_body paths under Config::vra)
        (
            "jit-vra",
            Mode::Jit,
            Config {
                vra: true,
                mmxv: true,
                mmxwb: true,
                mmxr: true,
                mmx_warm: true,
                mmx_loop: true,
                mmx_lazy: true,
                statemap: true,
                avxq: vmmate_x86::jit::AVXQ_ALL,
                ywb: true,
                ycache_loop: true,
                ..Config::default().with_levers("every").expect("every")
            },
        ),
        (
            "jit-vra-nommxv",
            Mode::Jit,
            Config {
                vra: true,
                mmxv: false,
                mmx_lazy: true,
                ..Config::default()
            },
        ),
        // (MMXR with YWB's kill switch set, VMMATE_X86_YWB=0; VEX and SSE
        // forms with slow paths inside MMX runs, Tr::escape's unstored-MMX assert)
        (
            "jit-mmxr-noywb",
            Mode::Jit,
            Config {
                mmxv: true,
                mmxwb: true,
                mmxr: true,
                mmx_warm: true,
                mmx_lazy: true,
                statemap: true,
                ywb: false,
                nzcv_carrier: true,
                avxq: vmmate_x86::jit::AVXQ_ALL,
                ..Config::default()
            },
        ),
        (
            "jit-mmxv-engine",
            Mode::Jit,
            Config {
                mmxv: true,
                mmx_lazy: true,
                avxq: vmmate_x86::jit::AVXQ_ALL,
                ywb: true,
                ycache_loop: true,
                x87_carry: true,
                x87_pe_sticky: true,
                x87_vcache: true,
                x87_screen_run: true,
                x87_f64: true,
                ..Config::default().with_levers("every").expect("every")
            },
        ),
    ]
}

fn assemble(snips: &[(String, String)]) -> testkit::Object {
    let src: String = snips
        .iter()
        .map(|(name, body)| {
            format!(
                ".globl _{name}\n_{name}:\n{}\n",
                format!("{PROLOGUE}; {body}; {EPILOGUE}").replace("; ", "\n")
            )
        })
        .chain(std::iter::once(".globl _zz_end\n_zz_end:\n".to_string()))
        .collect();
    testkit::assemble(&src).expect("assemble snippets")
}

/// Snippets that depend on the x87/MMX aliasing, where Rosetta's results differ from x86
/// (a MOVQ from MMn after FLD reads what MMn held, and
/// FXSAVE shows zero register images after MMX writes). They are checked between the emulator's
/// modes and against SDM values ([`aliasing_follows_the_sdm`]).
const ALIAS_SNIPPETS: &[(&str, &str)] = &[
    (
        "emms_then_x87",
        "emms; fldl 0x40(%rsi); fldl 0x48(%rsi); faddp; fstpl 0x80(%rdi); fnstsw %ax; \
         fldpi; fldl 0x50(%rsi)",
    ),
    (
        "x87_overflow_into_mmx",
        "fldl 0x40(%rsi); fnstsw %ax; movq %mm7,0x80(%rdi); movq %mm0,0x88(%rdi); \
         paddw %mm1,%mm7",
    ),
    (
        "x87_values_as_mmx",
        "emms; fldl 0x40(%rsi); fld1; fldpi; fldz; fldt 0x70(%rsi); movq %mm7,0x80(%rdi); \
         movq %mm6,0x88(%rdi); movq %mm5,0x90(%rdi); movq %mm4,0x98(%rdi); \
         movq %mm3,0xa0(%rdi); por %mm3,%mm4",
    ),
    (
        "mmx_then_x87",
        "movq 0x40(%rsi),%mm0; fstpt 0x80(%rdi); fnstsw %ax; fld %st(1); fstpt 0x90(%rdi); \
         fnstsw 0xa0(%rdi)",
    ),
    (
        "mmx_x87_same_block",
        "paddd %mm1,%mm0; fldz; fstpl 0x80(%rdi); psubd %mm2,%mm1; emms; fld1; fstpl 0x88(%rdi); \
         pxor %mm3,%mm2",
    ),
];

/// Mask the FXSAVE fields the emulator does not model, and the abridged tag byte: Rosetta
/// leaves the tags as they were after an MMX instruction (FXSAVE shows them empty after the
/// prologue's FNINIT), where x86 sets them all valid (SDM vol. 1 9.5.1). The tags are checked
/// against the SDM without the oracle ([`femms_empties_the_tags`]).
fn mask_fxsave(out: &mut (testkit::Snap, Vec<u8>)) {
    // (the register images too: Rosetta does not alias MMX onto them, see ALIAS_SNIPPETS)
    let img = &mut out.1[FXSAVE_AT..FXSAVE_AT + 512];
    img[4] = 0;
    img[6..32].fill(0);
    img[32..160].fill(0);
    img[160..].fill(0);
}

/// Run every case against the oracle in every mode; returns the mismatches.
fn check(
    oracle: &mut GoldenOracle,
    obj: &testkit::Object,
    names: &[String],
    seeds: u64,
) -> Vec<String> {
    let mut failures = Vec::new();
    for name in names {
        let code = obj.func(name);
        for seed in 1..=seeds {
            let mut rng = Rng(seed * 0x9e37_79b9 + code.len() as u64);
            let data: Vec<u8> = (0..4096).map(|_| rng.u64() as u8).collect();
            let snap = testkit::random_snap(&mut rng, data.len() as u64);
            let case = Case {
                name,
                code,
                data: &data,
                snap,
                flag_mask: fl::ARITH,
            };
            let mut want = match oracle.run(code, &data, &snap) {
                Ok(w) => w,
                Err(sig) => {
                    failures.push(format!(
                        "{name} seed {seed}: faulted under Rosetta ({sig})\n"
                    ));
                    continue;
                }
            };
            mask_fxsave(&mut want);
            for (mname, mode, cfg) in modes() {
                match testkit::run_emulated(&case, mode, cfg) {
                    Ok(mut got) => {
                        mask_fxsave(&mut got);
                        let d = testkit::diff(&want, &got, fl::ARITH);
                        if !d.is_empty() {
                            failures.push(format!("{name} seed {seed} [{mname}]:\n{d}"));
                        }
                    }
                    Err(f) => failures.push(format!("{name} seed {seed} [{mname}]: fault {f:?}\n")),
                }
            }
        }
    }
    failures
}

#[test]
fn mmx_snippets_match_rosetta() {
    let _g = testkit::lock();
    let Some(mut oracle) = GoldenOracle::start("mmx") else {
        return;
    };
    let snips: Vec<(String, String)> = SNIPPETS
        .iter()
        .map(|(n, b)| (n.to_string(), b.to_string()))
        .collect();
    let obj = assemble(&snips);
    let names: Vec<String> = snips.iter().map(|s| s.0.clone()).collect();
    let failures = check(&mut oracle, &obj, &names, 4);
    assert!(
        failures.is_empty(),
        "{} mismatches:\n{}",
        failures.len(),
        failures.join("")
    );
}

/// Random MMX streams: (template, source kinds). `{d}`/`{s}` are MMX registers, `{m}` a memory
/// operand, `{r}` a 32-bit GPR, `{i}` an immediate byte.
const FORMS: &[&str] = &[
    "movq {s},{d}",
    "movq {m},{d}",
    "movq {s},{m}",
    "movd {r},{d}",
    "movd {s},{r}",
    "movd {m},{d}",
    "movd {s},{m}",
    "paddb {s},{d}",
    "paddw {m},{d}",
    "paddd {s},{d}",
    "paddq {s},{d}",
    "psubb {s},{d}",
    "psubw {s},{d}",
    "psubd {m},{d}",
    "psubq {s},{d}",
    "paddsb {s},{d}",
    "paddsw {s},{d}",
    "paddusb {m},{d}",
    "paddusw {s},{d}",
    "psubsb {s},{d}",
    "psubsw {s},{d}",
    "psubusb {s},{d}",
    "psubusw {m},{d}",
    "pcmpeqb {s},{d}",
    "pcmpeqw {s},{d}",
    "pcmpeqd {m},{d}",
    "pcmpgtb {s},{d}",
    "pcmpgtw {s},{d}",
    "pcmpgtd {s},{d}",
    "pmullw {s},{d}",
    "pmulhw {s},{d}",
    "pmulhuw {m},{d}",
    "pmuludq {s},{d}",
    "pmuludq {m},{d}",
    "pmaddwd {s},{d}",
    "pand {s},{d}",
    "pandn {m},{d}",
    "por {s},{d}",
    "pxor {s},{d}",
    "punpcklbw {s},{d}",
    "punpcklwd {s},{d}",
    "punpckldq {s},{d}",
    "punpckhbw {s},{d}",
    "punpckhwd {m},{d}",
    "punpckhdq {s},{d}",
    "packsswb {s},{d}",
    "packssdw {s},{d}",
    "packuswb {m},{d}",
    "psllw ${i},{d}",
    "pslld ${i},{d}",
    "psllq ${i},{d}",
    "psrlw ${i},{d}",
    "psrld ${i},{d}",
    "psrlq ${i},{d}",
    "psraw ${i},{d}",
    "psrad ${i},{d}",
    "psllq {s},{d}",
    "psrlq {s},{d}",
    "psrlw {s},{d}",
    "pslld {m},{d}",
    "psrad {s},{d}",
    "pavgb {s},{d}",
    "pavgw {s},{d}",
    "pminub {s},{d}",
    "pmaxub {m},{d}",
    "pminsw {s},{d}",
    "pmaxsw {s},{d}",
    "psadbw {s},{d}",
    "pshufw ${i},{s},{d}",
    "pshufw ${i},{m},{d}",
    "pinsrw ${i},{r},{d}",
    "pextrw ${i},{s},{r}",
    "pmovmskb {s},{r}",
    "pshufb {s},{d}",
    "phaddw {s},{d}",
    "phsubd {s},{d}",
    "pmaddubsw {s},{d}",
    "pmulhrsw {s},{d}",
    "psignw {s},{d}",
    "pabsb {s},{d}",
    "palignr ${i},{s},{d}",
];

fn random_stream(rng: &mut Rng, n: usize) -> String {
    let mm = |rng: &mut Rng| format!("%mm{}", rng.below(8));
    let regs = ["%eax", "%ecx", "%edx", "%r8d", "%r9d", "%r10d", "%r11d"];
    let mut out = Vec::new();
    for _ in 0..n {
        let f = *rng.pick(FORMS);
        // memory: 8-byte aligned within the first 0x300 bytes of the inputs (RSI) or the
        // scratch output (RDI + 0x80..0xf8, below the FXSAVE image)
        let m = if rng.below(2) == 0 {
            format!("{}(%rsi)", 8 * rng.below(0x60))
        } else {
            format!("{}(%rdi)", 0x80 + 8 * rng.below(15))
        };
        let imm = match rng.below(4) {
            0 => rng.below(8),
            1 => rng.below(16) + 8,
            2 => rng.below(70),
            _ => rng.below(256),
        };
        let s = f
            .replace("{d}", &mm(rng))
            .replace("{s}", &mm(rng))
            .replace("{m}", &m)
            .replace("{r}", rng.pick(&regs))
            .replace("{i}", &imm.to_string());
        out.push(s);
    }
    out.join("; ")
}

#[test]
fn random_mmx_streams_match_rosetta() {
    let _g = testkit::lock();
    let Some(mut oracle) = GoldenOracle::start("mmx_random") else {
        return;
    };
    let mut rng = Rng(0x6d6d_785f_7261_6e64);
    let snips: Vec<(String, String)> = (0..48)
        .map(|k| (format!("r{k}"), random_stream(&mut rng, 24)))
        .collect();
    let obj = assemble(&snips);
    let names: Vec<String> = snips.iter().map(|s| s.0.clone()).collect();
    let failures = check(&mut oracle, &obj, &names, 2);
    let shown: Vec<String> = failures.iter().take(12).cloned().collect();
    assert!(
        failures.is_empty(),
        "{} mismatches (first {}):\n{}",
        failures.len(),
        shown.len(),
        shown.join("")
    );
}

// ---------------------------------------------------------------------------------------------
// Without the oracle

/// Run one snippet (with the prologue and epilogue) in every mode; all must agree. Returns the
/// interpreter's result.
fn run_all(body: &str, seed: u64) -> (testkit::Snap, Vec<u8>) {
    let mut rng = Rng(seed);
    let data: Vec<u8> = (0..4096).map(|_| rng.u64() as u8).collect();
    run_all_on(body, data, &mut rng)
}

/// [`run_all`] over the inputs `data`.
fn run_all_on(body: &str, data: Vec<u8>, rng: &mut Rng) -> (testkit::Snap, Vec<u8>) {
    let obj = assemble(&[("t".to_string(), body.to_string())]);
    let code = obj.func("t");
    let snap = testkit::random_snap(rng, data.len() as u64);
    let case = Case {
        name: "t",
        code,
        data: &data,
        snap,
        flag_mask: fl::ARITH,
    };
    let mut first: Option<(testkit::Snap, Vec<u8>)> = None;
    for (mname, mode, cfg) in modes() {
        let mut got = testkit::run_emulated(&case, mode, cfg).expect("run");
        if mode == Mode::Jit {
            got.0.mxcsr &= !testkit::NO_DE;
        }
        match &first {
            None => first = Some(got),
            Some(w) => {
                // the JIT's native x87 arithmetic may add its flags to MXCSR (a documented
                // deviation, x86-emulator.md 10.19): MXCSR's flags, also in FXSAVE, as the
                // interpreter's
                if mode == Mode::Jit {
                    got.0.mxcsr = (got.0.mxcsr & !0x3f) | (w.0.mxcsr & 0x3f);
                    let at = FXSAVE_AT + 24;
                    got.1[at] = (got.1[at] & !0x3f) | (w.1[at] & 0x3f);
                }
                let d = testkit::diff(w, &got, fl::ARITH);
                assert!(
                    d.is_empty(),
                    "{body} [{mname}] differs from the interpreter:\n{d}"
                );
            }
        }
    }
    first.unwrap()
}

/// AMD's FEMMS (0F 0E) is EMMS: every tag empty, TOP and the registers kept.
#[test]
fn femms_empties_the_tags() {
    let _g = testkit::lock();
    for (body, tags) in [
        ("paddw %mm1,%mm0", 0xffu8),
        ("paddw %mm1,%mm0; emms", 0),
        ("paddw %mm1,%mm0; .byte 0x0f,0x0e", 0),
    ] {
        let (_, out) = run_all(body, 7);
        let img = &out[FXSAVE_AT..FXSAVE_AT + 512];
        assert_eq!(img[4], tags, "{body}: tag byte");
        assert_eq!(
            u16::from_le_bytes([img[2], img[3]]) >> 11 & 7,
            0,
            "{body}: TOP"
        );
        // MM0's image keeps its value and the all-ones sign/exponent
        assert_eq!(&img[32 + 8..32 + 10], &[0xff, 0xff], "{body}: R0 exponent");
        assert_eq!(&img[32..40], &out[0x400..0x408], "{body}: R0 = MM0");
    }
}

/// x87 code after MMX code sees the registers as the 80-bit values MMX left (a NaN, an
/// infinity or the indefinite), and MMX code after x87 code reads the significands.
#[test]
fn x87_and_mmx_share_registers() {
    let _g = testkit::lock();
    let (_, out) = run_all(
        "mov $0x8000000000000000,%rax; movq %rax,%mm0; fstpt 0x80(%rdi); \
         emms; fld1; movq %mm0,0x90(%rdi)",
        3,
    );
    // MM0 = 2^63 with sign/exponent all ones: -infinity
    assert_eq!(&out[0x480..0x48a], &[0, 0, 0, 0, 0, 0, 0, 0x80, 0xff, 0xff]);
    // FSTP popped (TOP 1), FLD1 pushed 1.0 into R0 again: significand 0x8000000000000000
    assert_eq!(&out[0x490..0x498], &0x8000_0000_0000_0000u64.to_le_bytes());
    // an FILD m64 integer a double cannot hold: MMX reads its exact significand (review
    // 2026-10-20), not the double's
    let (_, out) = run_all(
        "mov $0x0123456789abcdef,%rax; mov %rax,0x80(%rdi); emms; fildll 0x80(%rdi); \
         movq %mm7,0x88(%rdi)",
        5,
    );
    assert_eq!(&out[0x488..0x490], &0x91a2_b3c4_d5e6_f780u64.to_le_bytes());
}

/// [`ALIAS_SNIPPETS`]: the emulator's modes agree, and the aliasing follows the SDM (MMX state:
/// TOP 0, all tags valid; FLD into it overflows; x87 pushes after EMMS land in R7, R6, ...;
/// an MMX register reads the significand of the 80-bit value).
#[test]
fn aliasing_follows_the_sdm() {
    let _g = testkit::lock();
    let q = |o: &[u8], at: usize| u64::from_le_bytes(o[at..at + 8].try_into().unwrap());
    let pi_sig = 0xc90f_daa2_2168_c235u64; // FLDPI: pi to 64 bits, rounded to nearest
    for &(name, body) in ALIAS_SNIPPETS {
        for seed in 1..=3 {
            let (snap, out) = run_all(body, seed);
            let img = &out[FXSAVE_AT..FXSAVE_AT + 512];
            let top = u16::from_le_bytes([img[2], img[3]]) >> 11 & 7;
            match name {
                "emms_then_x87" => {
                    assert_eq!((img[4], top), (0xc0, 6), "{name}: R6/R7 valid, TOP 6");
                    assert_eq!(q(&out, 0x438), pi_sig, "{name}: MM7 = pi's significand");
                }
                "x87_overflow_into_mmx" => {
                    assert_eq!(
                        q(&out, 0x480),
                        0xc000_0000_0000_0000,
                        "{name}: MM7 indefinite"
                    );
                    let sw = snap.gpr[0] as u16;
                    assert_eq!(sw & 0x0241, 0x0241, "{name}: IE, SF, C1 ({sw:#x})");
                    assert_eq!(sw >> 11 & 7, 7, "{name}: TOP 7");
                    assert_eq!(top, 0, "{name}: PADDW resets TOP");
                }
                "x87_values_as_mmx" => {
                    assert_eq!(q(&out, 0x488), 0x8000_0000_0000_0000, "{name}: MM6 = 1.0");
                    assert_eq!(q(&out, 0x490), pi_sig, "{name}: MM5 = pi");
                    assert_eq!(q(&out, 0x498), 0, "{name}: MM4 = 0.0");
                }
                "mmx_then_x87" => {
                    assert_eq!(
                        &out[0x480..0x488],
                        &out[0x140..0x148],
                        "{name}: significand"
                    );
                    assert_eq!(&out[0x488..0x48a], &[0xff, 0xff], "{name}: sign/exponent");
                }
                "mmx_x87_same_block" => {
                    assert_eq!(
                        q(&out, 0x480),
                        0xfff8_0000_0000_0000,
                        "{name}: FLDZ overflowed"
                    );
                    assert_eq!(q(&out, 0x488), 1f64.to_bits(), "{name}: FLD1 after EMMS");
                }
                _ => panic!("{name}: no expectation"),
            }
        }
    }
}

/// The translated forms run without the interpreter helper once the x87 unit is in MMX state
/// (only the first MMX instruction after FNINIT enters it through the helper).
#[test]
fn translated_forms_skip_the_helper() {
    use std::sync::atomic::Ordering;
    use vmmate_x86::jit::{HELPER_PROFILE, helper_profile};
    let _g = testkit::lock();
    HELPER_PROFILE.store(true, Ordering::SeqCst);
    let mmx_helpers = || {
        helper_profile()
            .iter()
            .filter(|(k, _)| {
                [
                    "MovdQ",
                    "MovqX",
                    "Pi(",
                    "PshiftImm",
                    "Pshufw",
                    "Pinsrw",
                    "Pextrw",
                    "Pmovmskb",
                ]
                .iter()
                .any(|p| k.starts_with(p))
                    || k.starts_with("Vx(Pshufb")
            })
            .map(|e| e.1)
            .sum::<u64>()
    };
    let before = mmx_helpers();
    let body = "mov $50,%ecx; 1: movd %eax,%mm0; movd %mm1,%edx; movq %rdx,%mm2; movq %mm3,%r8; \
        movq 0x40(%rsi),%mm4; movq %mm5,0x80(%rdi); movq2dq %mm3,%xmm0; movdq2q %xmm1,%mm4; \
        paddb %mm1,%mm0; paddw 0x40(%rsi),%mm1; paddq %mm3,%mm2; psubsw %mm4,%mm3; \
        pcmpgtd %mm5,%mm4; pmullw %mm6,%mm5; pmuludq %mm7,%mm6; pand %mm0,%mm7; pandn %mm1,%mm0; \
        por %mm2,%mm1; pxor %mm3,%mm2; punpcklbw %mm4,%mm3; punpckhwd %mm5,%mm4; \
        packsswb %mm6,%mm5; packssdw %mm7,%mm6; packuswb %mm0,%mm7; psllw $3,%mm0; \
        psrad $5,%mm1; psrlq $9,%mm2; psllq %mm3,%mm4; psrlq 0x48(%rsi),%mm5; pavgb %mm6,%mm7; \
        pminub %mm0,%mm1; pmaxsw %mm1,%mm2; pshufw $0x4e,%mm2,%mm3; pinsrw $1,%eax,%mm4; \
        pextrw $2,%mm4,%r9d; pmovmskb %mm5,%r10d; pshufb %mm6,%mm7; emms; dec %ecx; jnz 1b";
    run_all(body, 11);
    let n = mmx_helpers() - before;
    // interp mode does not use the helper; each of the JIT modes enters MMX state once
    // through it (the prologue's first MOVQ)
    let jit_modes = modes().iter().filter(|m| m.1 == Mode::Jit).count() as u64;
    assert_eq!(n, jit_modes, "{:?}", helper_profile());
}

/// XPERF-AVX (`Config::avxq`'s AVXQ_FORMS): the MMX forms that ran through the helper
/// (PSADBW, PABSW, PSIGNW, PMADDUBSW, PALIGNR, PMULHUW, PMULHRSW) and the rest of their groups
/// run natively in a loop: no helper call for them with the lever, and some without it (the
/// count sees them).
#[test]
fn avxq_forms_skip_the_helper() {
    use std::sync::atomic::Ordering;
    use vmmate_x86::jit::{AVXQ_FORMS, HELPER_PROFILE, helper_profile};
    let _g = testkit::lock();
    HELPER_PROFILE.store(true, Ordering::SeqCst);
    let forms = || {
        helper_profile()
            .iter()
            .filter(|(k, _)| {
                [
                    "Pi(Sadbw",
                    "Pi(MulHi16",
                    "Pi(Maddwd",
                    "Vx(Pabs",
                    "Vx(Psign",
                    "Vx(Pmaddubsw",
                    "Vx(Pmulhrsw",
                    "Vx(Phadd",
                    "Vx(Phsub",
                    "Vx(Palignr",
                ]
                .iter()
                .any(|p| k.starts_with(p))
            })
            .map(|e| e.1)
            .sum::<u64>()
    };
    let body = "mov $40,%ecx; 1: psadbw %mm1,%mm0; psadbw 0x40(%rsi),%mm2; pabsw %mm3,%mm4; \
        pabsb 0x48(%rsi),%mm5; pabsd %mm6,%mm7; psignw %mm1,%mm2; psignb %mm3,%mm3; \
        psignd 0x50(%rsi),%mm4; pmaddubsw %mm5,%mm6; pmaddubsw 0x58(%rsi),%mm7; \
        palignr $3,%mm0,%mm1; palignr $8,%mm2,%mm3; palignr $13,0x60(%rsi),%mm4; \
        palignr $0,%mm5,%mm6; palignr $16,%mm6,%mm7; pmulhuw %mm1,%mm0; pmulhw 0x68(%rsi),%mm2; \
        pmaddwd %mm3,%mm4; pmulhrsw %mm5,%mm6; phaddw %mm7,%mm0; phaddd %mm1,%mm2; \
        phaddsw %mm3,%mm4; phsubw %mm5,%mm6; phsubd %mm7,%mm0; phsubsw 0x70(%rsi),%mm1; \
        dec %ecx; jnz 1b";
    let obj = assemble(&[("t".to_string(), body.to_string())]);
    let mut rng = Rng(3);
    let data: Vec<u8> = (0..4096).map(|_| rng.u64() as u8).collect();
    let case = Case {
        name: "t",
        code: obj.func("t"),
        data: &data,
        snap: testkit::random_snap(&mut rng, data.len() as u64),
        flag_mask: fl::ARITH,
    };
    let mut counts = Vec::new();
    for avxq in [0, AVXQ_FORMS] {
        let before = forms();
        let cfg = Config {
            avxq,
            ..Config::default()
        };
        testkit::run_emulated(&case, Mode::Jit, cfg).expect("run");
        counts.push(forms() - before);
    }
    assert!(counts[0] >= 40 * 25, "{counts:?}");
    assert_eq!(counts[1], 0, "{:?}", helper_profile());
}

/// The AVXQ_FORMS MMX forms on saturation and sign edges (words and bytes from 0, 1, -1, the
/// extremes and their neighbours; PMADDUBSW's 255 * -128 pairs, PMULHRSW's -32768 * -32768):
/// every JIT mode, the lever's included, as the interpreter.
#[test]
fn avxq_forms_on_edges() {
    let _g = testkit::lock();
    const EDGES: [u16; 12] = [
        0, 1, 0xffff, 0x7fff, 0x8000, 0x8001, 0x7ffe, 0x00ff, 0xff00, 0x80ff, 0x7f80, 0x0080,
    ];
    let body = "psadbw %mm1,%mm0; pabsw %mm2,%mm1; pabsb %mm3,%mm2; pabsd %mm4,%mm3; \
        psignw %mm5,%mm4; psignb %mm6,%mm5; psignd %mm7,%mm6; movq 0x40(%rsi),%mm7; \
        pmaddubsw %mm0,%mm7; movq 0x48(%rsi),%mm0; pmaddubsw 0x50(%rsi),%mm0; \
        movq 0x58(%rsi),%mm1; pmulhrsw %mm1,%mm1; movq 0x60(%rsi),%mm2; pmulhw %mm2,%mm2; \
        movq 0x68(%rsi),%mm3; pmulhuw 0x70(%rsi),%mm3; movq 0x78(%rsi),%mm4; pmaddwd %mm4,%mm4; \
        movq 0x80(%rsi),%mm5; phaddsw 0x88(%rsi),%mm5; movq 0x90(%rsi),%mm6; \
        phsubsw %mm5,%mm6; palignr $7,0x98(%rsi),%mm6; palignr $15,%mm6,%mm5";
    for seed in 1..=24u64 {
        let mut rng = Rng(seed);
        let mut data = vec![0u8; 4096];
        for w in data.chunks_mut(2) {
            let e = EDGES[rng.below(EDGES.len() as u64) as usize];
            w.copy_from_slice(&e.to_le_bytes());
        }
        run_all_on(body, data, &mut rng);
    }
}

#[test]
fn decoder_forms() {
    use vmmate_x86::decode::{self, CvtPi, Op, Operand, Pi};
    let d32 = |b: &[u8]| decode::decode32(b, 0x1000).expect("decode32");
    let d64 = |b: &[u8]| decode::decode(b, 0x1000).expect("decode");
    let mm = Operand::Mmx;
    let i = d32(&[0x0f, 0x6e, 0xc1]); // movd %ecx,%mm0
    assert_eq!(
        (i.op, i.ops[0], i.ops[1]),
        (Op::MovdQ, mm(0), Operand::Gpr { num: 1, size: 4 })
    );
    let i = d32(&[0x0f, 0xef, 0xc9]); // pxor %mm1,%mm1
    assert_eq!((i.op, i.ops[0], i.ops[1]), (Op::Pi(Pi::Xor), mm(1), mm(1)));
    let i = d32(&[0x66, 0x0f, 0xef, 0xc9]); // pxor %xmm1,%xmm1
    assert_eq!(i.ops[0], Operand::Xmm(1));
    let i = d32(&[0x0f, 0x77]);
    assert_eq!(i.op, Op::Emms);
    let i = d32(&[0x0f, 0x0e]);
    assert_eq!(i.op, Op::Emms);
    let i = d64(&[0x41, 0x0f, 0x6f, 0xc1]); // movq %mm1,%mm0 (REX.B ignored)
    assert_eq!((i.op, i.ops[0], i.ops[1]), (Op::MovqX, mm(0), mm(1)));
    let i = d64(&[0x45, 0x0f, 0xfe, 0xd3]); // paddd %mm3,%mm2 (REX.R/B ignored)
    assert_eq!((i.ops[0], i.ops[1]), (mm(2), mm(3)));
    let i = d64(&[0xf3, 0x0f, 0xd6, 0xc1]); // movq2dq %mm1,%xmm0
    assert_eq!(
        (i.op, i.ops[0], i.ops[1]),
        (Op::MovqX, Operand::Xmm(0), mm(1))
    );
    let i = d64(&[0xf2, 0x41, 0x0f, 0xd6, 0xc1]); // movdq2q %xmm9,%mm0
    assert_eq!(
        (i.op, i.ops[0], i.ops[1]),
        (Op::MovqX, mm(0), Operand::Xmm(9))
    );
    let i = d32(&[0x0f, 0x2a, 0x06]); // cvtpi2ps (%esi),%xmm0
    assert_eq!(i.op, Op::Cvtpi(CvtPi::Pi2Ps));
    let i = d32(&[0x0f, 0x60, 0x06]); // punpcklbw (%esi),%mm0: a 4-byte read
    assert!(matches!(i.ops[1], Operand::Mem(m) if m.size == 4));
    let i = d32(&[0x0f, 0x38, 0x00, 0xc1]); // pshufb %mm1,%mm0
    assert_eq!((i.ops[0], i.ops[1]), (mm(0), mm(1)));
    // PUNPCKLQDQ/PUNPCKHQDQ and the 66-only shifts have no MMX form
    assert!(decode::decode32(&[0x0f, 0x6c, 0xc1], 0).is_err());
    assert!(decode::decode32(&[0x0f, 0x73, 0xf8, 0x01], 0).is_err());
}

/// XPERF-MMXLAZY (`Config::mmx_lazy`): the doubles translated MMX writes leave stale
/// reach every reader as the eager path writes them: FNSAVE, FXSAVE and FNSTENV's tag word right
/// after MMX writes, FRSTOR of that image, x87 stores, loads, FXCH and arithmetic on the
/// aliased registers without EMMS (in the block of the writes and after a loop of MMX blocks),
/// x87 code after EMMS, FNINIT then FXSAVE/FNSAVE (the registers' old contents), and a helper
/// form between two native writes of one register. Every JIT mode, the lazy ones included, as
/// the interpreter.
#[test]
fn lazy_doubles_reach_every_reader() {
    let _g = testkit::lock();
    const BODIES: &[&str] = &[
        "paddw %mm1,%mm0; psubw %mm2,%mm3; pmullw %mm4,%mm5; movq %mm6,%mm7; \
         fnsave 0x300(%rdi); frstor 0x300(%rdi); paddw %mm0,%mm1",
        "pxor %mm1,%mm0; psubw %mm2,%mm3; fxsave 0x400(%rdi); paddd %mm3,%mm2",
        "mov $3,%ecx; 1: paddw %mm1,%mm0; psubw %mm2,%mm3; pxor %mm0,%mm4; dec %ecx; jnz 1b; \
         fstpt 0x80(%rdi); fld %st(2); fstpl 0x90(%rdi); fxch %st(3); fstpt 0x98(%rdi); \
         fnstsw 0xa8(%rdi)",
        "paddd %mm1,%mm0; psubd %mm2,%mm1; fstpt 0x80(%rdi); fadd %st(1),%st(0); \
         fstpt 0x90(%rdi); fnsave 0x300(%rdi)",
        "paddw %mm1,%mm0; psubd %mm2,%mm1; emms; fldl 0x40(%rsi); fldl 0x48(%rsi); faddp; \
         fstpl 0x80(%rdi); fnsave 0x300(%rdi)",
        "paddw %mm1,%mm0; pmullw %mm2,%mm7; fninit; fxsave 0x400(%rdi); fnsave 0x300(%rdi)",
        "paddw %mm1,%mm0; emms; fnstenv 0x300(%rdi); fldz; fnstenv 0x320(%rdi)",
        "paddw %mm1,%mm0; psraw %mm2,%mm0; paddw %mm3,%mm0; fnsave 0x300(%rdi)",
        // an FILD m64 integer rounded up (RC 10) then kept through MMX state's entry (the
        // helper's): its double is not its nearest rounding, which no run may recompute
        "emms; fnstcw 0x340(%rdi); orw $0x0800,0x340(%rdi); fldcw 0x340(%rdi); \
         fildll 0x40(%rsi); paddw %mm1,%mm2; psubw %mm3,%mm4; fnsave 0x300(%rdi); \
         fldcw 0x340(%rdi)",
        // XSAVE of the x87 and SSE components after lazy writes, then XRSTOR of it over FNINIT
        // and x87 code on the restored MMX registers
        "paddw %mm1,%mm0; psubw %mm2,%mm3; pmullw %mm4,%mm5; lea 0x500(%rdi),%rbx; \
         and $-64,%rbx; xor %eax,%eax; mov $8,%ecx; 2: mov %rax,0x1f8(%rbx,%rcx,8); dec %ecx; \
         jnz 2b; mov $3,%eax; xor %edx,%edx; xsave (%rbx); fninit; xrstor (%rbx); \
         fstpt 0x80(%rdi); fxch %st(2); fstpt 0x90(%rdi); fnstsw 0xa0(%rdi)",
    ];
    for body in BODIES {
        for seed in 1..=3 {
            run_all(body, seed);
        }
    }
}

/// (After x264's 4x4 DCT, GPL-2.0-or-later, x264 project.)
/// A 4x4 MMX butterfly transform (45 MMX instructions and `ret`, with no REX prefixes so the
/// assembled bytes decode identically in 32- and 64-bit mode): loads four 4-byte rows from
/// `(%rcx)` with `movd`, widens with `punpcklbw` against a zeroed register, and runs two
/// add/subtract butterfly passes with a 4x4 word transpose between them.
const MMX_BUTTERFLY: &str = "\
.text
movd (%rcx), %mm0
movd 16(%rcx), %mm1
movd 32(%rcx), %mm2
movd 48(%rcx), %mm3
pxor %mm7, %mm7
punpcklbw %mm7, %mm0
punpcklbw %mm7, %mm1
punpcklbw %mm7, %mm2
punpcklbw %mm7, %mm3
movq %mm0, %mm4
paddw %mm1, %mm0
psubw %mm1, %mm4
movq %mm2, %mm5
paddw %mm3, %mm2
psubw %mm3, %mm5
movq %mm0, %mm6
paddw %mm2, %mm0
psubw %mm2, %mm6
movq %mm4, %mm1
paddw %mm5, %mm4
psubw %mm5, %mm1
movq %mm0, %mm2
punpcklwd %mm4, %mm0
punpckhwd %mm4, %mm2
movq %mm1, %mm3
punpcklwd %mm6, %mm1
punpckhwd %mm6, %mm3
movq %mm0, %mm4
punpckldq %mm1, %mm0
punpckhdq %mm1, %mm4
movq %mm2, %mm5
punpckldq %mm3, %mm2
punpckhdq %mm3, %mm5
movq %mm0, %mm1
paddw %mm4, %mm0
psubw %mm4, %mm1
movq %mm2, %mm3
paddw %mm5, %mm2
psubw %mm5, %mm3
movq %mm0, %mm6
paddw %mm2, %mm0
psubw %mm2, %mm6
movq %mm1, %mm7
paddw %mm3, %mm1
psubw %mm3, %mm7
ret
";

/// The host words of the block at the start of `code`, translated with `cfg` from the test
/// window's code region.
fn words_of(code: &[u8], cfg: Config) -> usize {
    let w = testkit::window();
    assert!(code.len() < testkit::CODE_LIMIT);
    // SAFETY: the window is mapped read/write for the life of the process; the caller holds
    // testkit::lock.
    let region = unsafe { std::slice::from_raw_parts_mut(w.code as *mut u8, testkit::CODE_REGION) };
    region.fill(0xcc);
    region[..code.len()].copy_from_slice(code);
    vmmate_x86::jit::block_words(cfg, w.code)
        .expect("block")
        .len()
}

/// XPERF-MMXLAZY: host words of the 4x4 MMX butterfly block and of each instruction
/// in a run of PADDW/PSUBW, without and with `Config::mmx_lazy` (x64 and i386 decoding of the
/// same bytes: the MMX forms have no REX here). A write drops its double (ten instructions and
/// a store).
#[test]
fn lazy_doubles_shrink_mmx_butterfly() {
    let _g = testkit::lock();
    let butterfly = testkit::assemble(MMX_BUTTERFLY).expect("assemble").text;
    let seq = |k: usize| -> Vec<u8> {
        (0..k)
            .flat_map(|j| {
                if j % 2 == 0 {
                    [0x0f, 0xfd, 0xc1] // paddw %mm1,%mm0
                } else {
                    [0x0f, 0xf9, 0xd3] // psubw %mm3,%mm2
                }
            })
            .chain([0xc3])
            .collect()
    };
    for bits32 in [false, true] {
        let cfg = |mmx_lazy| Config {
            mmx_lazy,
            bits32,
            ..Config::default()
        };
        let (eager, lazy) = (
            words_of(&butterfly, cfg(false)),
            words_of(&butterfly, cfg(true)),
        );
        let per = |mmx_lazy| {
            (words_of(&seq(32), cfg(mmx_lazy)) - words_of(&seq(16), cfg(mmx_lazy))) as f64 / 16.0
        };
        let (pe, pl) = (per(false), per(true));
        eprintln!(
            "bits32 {bits32}: MMX butterfly block {eager} host words eager ({:.1} per MMX instruction), \
             {lazy} lazy ({:.1}); PADDW/PSUBW {pe:.1} -> {pl:.1} words per instruction",
            eager as f64 / 45.0,
            lazy as f64 / 45.0
        );
        assert!(
            pe - pl >= 11.0,
            "bits32 {bits32}: {pe} -> {pl} words per PADDW/PSUBW"
        );
        assert!(lazy * 2 < eager, "bits32 {bits32}: {eager} -> {lazy} words");
    }
}

/// OPT-X64 MMXV (`Config::mmxv`): MMX copies kept in pool registers give the
/// interpreter's results (every mode of [`modes`], the MMXV arms included): one register as both
/// operands, a MOVQ-shared register written, the lane-by-lane forms on shared and own registers,
/// the 64-bit forms on NEON, the GPR forms reading copies, a helper form and VEX code between
/// MMX instructions, MOVD/MOVQ to and from GPRs, memory and XMM, x87 save/restore of copied
/// registers, a loop, and CVTPI2PS of a copy whose register's upper half is not zero (MXCSR's PE
/// as the interpreter's, read back by STMXCSR).
#[test]
fn mmxv_copies_match_the_interpreter() {
    let _g = testkit::lock();
    const BODIES: &[&str] = &[
        "paddw %mm0,%mm0; psubw %mm0,%mm1; pmullw %mm1,%mm1; movq %mm1,0x80(%rdi)",
        "movq %mm0,%mm4; paddw %mm1,%mm0; psubw %mm4,%mm1; movq %mm4,0x80(%rdi); \
         movq %mm0,0x88(%rdi); movq %mm4,%mm4; paddw %mm4,%mm4",
        "movq %mm2,%mm3; pshufw $0x1b,%mm3,%mm3; pshufw $0x4e,%mm2,%mm5; pshufb %mm2,%mm2; \
         pmaddubsw %mm3,%mm3; psignw %mm5,%mm5; pabsw %mm3,%mm3; pabsb %mm6,%mm7; \
         pmulhrsw %mm7,%mm7; psadbw %mm1,%mm1; pmaddwd %mm2,%mm6; pmulhw %mm6,%mm6",
        "packsswb %mm0,%mm0; packuswb %mm1,%mm2; packssdw %mm2,%mm3; phaddw %mm2,%mm2; \
         phsubd %mm3,%mm4; phaddsw %mm4,%mm5; punpckhbw %mm4,%mm4; punpcklwd %mm5,%mm6; \
         punpckhdq %mm6,%mm7; pcmpeqb %mm7,%mm7; pcmpgtw %mm6,%mm5; pavgb %mm5,%mm4",
        "psllq $7,%mm0; psrlq $63,%mm1; psraw $15,%mm2; psrld $0,%mm3; psllw $16,%mm4; \
         psraw $40,%mm5; psrlw $16,%mm6; pand %mm0,%mm1; pandn %mm1,%mm2; por %mm2,%mm3; \
         pxor %mm3,%mm3; paddq %mm1,%mm4; psubq %mm4,%mm5; pmuludq %mm5,%mm6; pandn %mm6,%mm6",
        "paddw %mm1,%mm0; psraw %mm2,%mm0; paddw %mm0,%mm1; movq %mm0,0x80(%rdi); \
         movq %mm1,0x88(%rdi)",
        "paddw %mm1,%mm0; vpaddw %ymm1,%ymm2,%ymm3; paddw %mm0,%mm2; vpxor %ymm3,%ymm3,%ymm4; \
         vpmullw %ymm3,%ymm2,%ymm5; psubw %mm2,%mm0; pmullw %mm0,%mm2; vzeroupper",
        "movd %eax,%mm0; movq %rbx,%mm1; paddd %mm0,%mm1; movd %mm1,%ecx; movq %mm1,%rdx; \
         movd %mm1,0x80(%rdi); movq2dq %mm1,%xmm3; movdq2q %xmm4,%mm2; paddb %mm2,%mm1; \
         movq %mm1,0x88(%rdi); movd 0x40(%rsi),%mm3; movq 0x48(%rsi),%mm4; paddd %mm3,%mm4; \
         movntq %mm4,0x90(%rdi); cvtpi2ps %mm4,%xmm5; cvttps2pi %xmm5,%mm6; paddd %mm6,%mm4",
        "paddw %mm1,%mm0; movq %mm0,%mm7; fnsave 0x300(%rdi); frstor 0x300(%rdi); \
         paddw %mm7,%mm0; fxsave 0x400(%rdi); fxrstor 0x400(%rdi); psubw %mm0,%mm7; emms; \
         fldl 0x40(%rsi); fstpl 0x80(%rdi)",
        "mov $5,%ecx; 1: paddw %mm1,%mm0; movq %mm0,%mm2; psubw %mm3,%mm2; pxor %mm2,%mm1; \
         dec %ecx; jnz 1b; movq %mm1,0x80(%rdi)",
        "paddb %mm1,%mm0; pextrw $2,%mm0,%eax; pinsrw $1,%eax,%mm1; pmovmskb %mm1,%ecx; \
         palignr $3,%mm1,%mm0; psllq %mm2,%mm0; psrlq %mm1,%mm3; paddw %mm0,%mm3",
        "movl $0x1f80,0x100(%rdi); ldmxcsr 0x100(%rdi); pcmpeqb %mm0,%mm0; psrld $1,%mm0; \
         mov $3,%eax; movd %eax,%mm1; pshufw $0,%mm1,%mm0; cvtpi2ps %mm0,%xmm1; \
         stmxcsr 0x104(%rdi)",
        // (OPT-X64 MMXWARM: loops that start with their MMX run: a two-row PAVGB loop; one with
        // an EMMS, one with an x87 form, one with a helper MMX form, none of which may take the
        // warm head but the last)
        "mov %rsi,%r8; mov %rdi,%rcx; mov $8,%r9; mov $16,%r10; mov $24,%rax; mov $8,%rdx; \
         mov $6,%r11d; 1: movq (%r8),%mm0; movq (%r8,%r9),%mm1; pavgb (%r8,%r10),%mm0; \
         pavgb (%r8,%rax),%mm1; leaq (%r8,%r9,2),%r8; movq %mm0,(%rcx); movq %mm1,(%rcx,%rdx); \
         leaq (%rcx,%rdx,2),%rcx; subl $2,%r11d; jg 1b",
        "mov $4,%ecx; 1: paddw %mm1,%mm0; psubw %mm0,%mm2; emms; dec %ecx; jnz 1b; \
         movq %mm2,0x80(%rdi)",
        "mov $3,%ecx; 1: paddw %mm1,%mm0; fldz; fstp %st(0); dec %ecx; jnz 1b; \
         movq %mm0,0x80(%rdi)",
        "mov $3,%ecx; 1: paddw %mm1,%mm0; psrlw %mm2,%mm0; psubw %mm0,%mm3; dec %ecx; jnz 1b; \
         movq %mm3,0x80(%rdi)",
        // (OPT-X64 MMXLOOP: TGAP's mmx_mixed loop; a loop whose MOVQs rotate MM0..MM2 through
        // the pool, so the back edge moves the copies in a cycle; one with a MOVQ load and a
        // store, and one with a helper form, whose copies the back edge loads again)
        "mov $5,%ecx; pxor %mm7,%mm7; 1: paddw %mm1,%mm0; pmullw %mm1,%mm2; \
         punpcklbw %mm7,%mm3; packuswb %mm1,%mm4; psadbw %mm1,%mm5; paddw %mm1,%mm0; \
         pmullw %mm1,%mm2; punpcklbw %mm7,%mm3; packuswb %mm1,%mm4; psadbw %mm1,%mm5; \
         sub $1,%ecx; jnz 1b; movq %mm0,0x80(%rdi); movq %mm5,0x88(%rdi)",
        "mov $7,%ecx; 1: movq %mm0,%mm3; movq %mm1,%mm0; movq %mm2,%mm1; movq %mm3,%mm2; \
         paddw %mm4,%mm0; dec %ecx; jnz 1b; movq %mm0,0x80(%rdi); movq %mm1,0x88(%rdi); \
         movq %mm2,0x90(%rdi)",
        "mov %rsi,%rax; mov $6,%ecx; 1: paddb %mm1,%mm0; movq (%rax),%mm2; psubb %mm2,%mm1; \
         movq %mm1,0x80(%rdi,%rcx,8); lea 8(%rax),%rax; dec %ecx; jnz 1b",
        "mov $4,%ecx; 1: paddw %mm1,%mm0; psllw %mm2,%mm3; paddw %mm3,%mm0; psubw %mm0,%mm1; \
         dec %ecx; jnz 1b; movq %mm0,0x80(%rdi); movq %mm1,0x88(%rdi)",
        // (warm loops whose flags are live across the back edge, a Jcc
        // and an ADD before it, the carrier's record form at the warm head)
        "mov %rsi,%rax; mov $5,%ecx; stc; 1: movq (%rax),%mm0; paddw %mm0,%mm1; adc %edx,%edx; \
         lea 8(%rax),%rax; add $-1,%ecx; jnz 1b; movq %mm1,0x80(%rdi); adc %edx,%ebx",
        "mov %rsi,%rax; mov $5,%ecx; 1: movq (%rax),%mm0; psubw %mm0,%mm1; sbb %ebx,%edx; \
         lea 8(%rax),%rax; sub $1,%ecx; ja 1b; movq %mm1,0x80(%rdi); setc %bl",
        // (VEX and SSE forms with interpreter slow paths, Tr::escape, between
        // unstored MMX writes; MXCSR's directed rounding sends CVTPD2DQ to its helper)
        "paddw %mm1,%mm0; vaddps %ymm1,%ymm2,%ymm3; psubw %mm0,%mm2; vdivps %ymm3,%ymm4,%ymm6; \
         paddw %mm2,%mm0; vcvttpd2dq %ymm4,%xmm5; pxor %mm0,%mm3; vminps %ymm6,%ymm1,%ymm7; \
         movq %mm0,0x80(%rdi); movq %mm3,0x88(%rdi)",
        "movl $0x3f80,0x100(%rdi); ldmxcsr 0x100(%rdi); paddw %mm1,%mm0; cvtpd2dq %xmm1,%xmm2; \
         psubw %mm0,%mm2; vcvtpd2dq %ymm3,%xmm4; paddw %mm2,%mm4; addsubps %xmm5,%xmm6; \
         movq %mm4,0x80(%rdi); movl $0x1f80,0x100(%rdi); ldmxcsr 0x100(%rdi)",
        "mov $4,%ecx; 1: movq (%rsi),%mm0; paddw %mm0,%mm1; vmaxpd %ymm1,%ymm2,%ymm3; \
         psubw %mm1,%mm2; vsqrtps %ymm3,%ymm4; dec %ecx; jnz 1b; movq %mm2,0x80(%rdi)",
        // (OPT-X64 MMXR: more unstored values than a raising form protects; an SSE form, a DIV
        // and integer memory forms inside a run)
        "paddw %mm1,%mm0; psubw %mm3,%mm2; paddb %mm5,%mm4; pxor %mm7,%mm6; paddw %mm0,%mm1; \
         movq 0x40(%rsi),%mm3; movq %mm1,0x80(%rdi); add 0x48(%rsi),%rax; mov %rax,0x90(%rdi); \
         movq %mm2,0x88(%rdi); movq %mm4,0x98(%rdi); movq %mm6,0xa0(%rdi)",
        "paddw %mm1,%mm0; movaps 0x40(%rsi),%xmm1; psubw %mm0,%mm2; addps %xmm1,%xmm1; \
         movq %mm2,0x80(%rdi)",
        "paddw %mm1,%mm0; mov $7,%ecx; xor %edx,%edx; mov $100,%eax; div %ecx; test %eax,%eax; \
         psubw %mm0,%mm2; movq %mm2,0x80(%rdi)",
    ];
    for body in BODIES {
        for seed in 1..=3 {
            run_all(body, seed);
        }
    }
}

/// OPT-X64 MMXR: unstored MMX values across a region's forks and a
/// function unit's call into an MMX leaf, as the interpreter has them (the modes
/// "jit-mmxr-region" and "jit-mmxr-unit", beside the block translator's).
#[test]
fn mmxr_regions_and_units_match_the_interpreter() {
    use std::sync::atomic::Ordering::SeqCst;
    let _g = testkit::lock();
    // (a region holds no MMX form: its paths stop before one. The first two bodies form a
    // region between MMX runs whose values are unstored at its entry and read after it; the
    // others keep MMX inside the forks and a call, which go to the block translator)
    const REGION_BODIES: &[&str] = &[
        "paddw %mm1,%mm0; movq 0x40(%rsi),%mm2; pxor %mm0,%mm3; mov $9,%ecx; \
         1: test $1,%cl; jnz 3f; add %eax,%ebx; 2: dec %ecx; jnz 1b; jmp 9f; \
         3: sub %edx,%ebx; mov %ebx,0x40(%rdi); jmp 2b; 9: psubw %mm0,%mm2; movq %mm2,0x80(%rdi); \
         movq %mm3,0x88(%rdi)",
        "mov $7,%ecx; 1: test $1,%cl; jnz 3f; test $2,%cl; jnz 5f; add %eax,%ebx; \
         2: dec %ecx; jnz 1b; jmp 9f; 3: imul %edx,%ebx; jmp 2b; 5: xor %esi,%ebx; jmp 2b; \
         9: paddw %mm1,%mm0; movd %ebx,%mm4; paddd %mm4,%mm0; movq 0x48(%rsi),%mm5; \
         movq %mm0,0x80(%rdi); movq %mm5,0x88(%rdi)",
    ];
    const BODIES: &[&str] = &[
        "mov $6,%ecx; 1: paddw %mm1,%mm0; test $1,%ecx; jz 2f; psubw %mm0,%mm2; \
         movq 0x40(%rsi),%mm5; movq %mm2,0x80(%rdi); 2: pxor %mm0,%mm3; movq 0x48(%rsi),%mm4; \
         paddw %mm4,%mm3; dec %ecx; jnz 1b; movq %mm3,0x88(%rdi); movq %mm2,0x90(%rdi)",
        "paddw %mm1,%mm0; call 3f; psubw %mm0,%mm2; movq %mm2,0x80(%rdi); jmp 4f; \
         3: paddw %mm0,%mm1; movq 0x40(%rsi),%mm3; pxor %mm3,%mm1; movq %mm1,0x88(%rdi); ret; \
         4: paddw %mm1,%mm2; movq %mm5,0x90(%rdi)",
        "mov $4,%ecx; 1: paddw %mm1,%mm0; cmp $2,%ecx; jne 2f; call 3f; 2: movq %mm0,0x80(%rdi); \
         dec %ecx; jnz 1b; jmp 4f; 3: psubw %mm0,%mm1; add 0x40(%rsi),%rax; movq %mm1,0x88(%rdi); \
         ret; 4: movq %mm1,0x90(%rdi)",
    ];
    let tier2 = std::env::var_os("TIER2_PASS").is_some()
        || std::env::var_os("VMMATE_X86_TIER2_FORCE").is_some();
    let k0 = vmmate_x86::jit::MMXR_KEPT.load(SeqCst);
    for body in REGION_BODIES {
        let r0 = vmmate_x86::jit::REGIONS.load(SeqCst);
        for seed in 1..=3 {
            run_all(body, seed);
        }
        assert!(
            tier2 || vmmate_x86::jit::REGIONS.load(SeqCst) > r0,
            "{body}: no region formed: the case does not test what it says"
        );
    }
    for body in BODIES {
        for seed in 1..=3 {
            run_all(body, seed);
        }
    }
    assert!(
        vmmate_x86::jit::MMXR_KEPT.load(SeqCst) > k0,
        "no MMXR-kept form: the case does not test what it says"
    );
}

/// Two-row MMX averaging loop starting with a `movq` load: averages two 8-byte rows against a
/// second and third source with `pavgb`, stores both rows, advances pointers with `lea`,
/// decrements the counter by 2, branches back to its first instruction with `jg`, and returns.
const MMX_AVG_LOOP: &str = "\
.text
1:
movq (%rsi), %mm0
movq (%rsi,%r8), %mm1
pavgb (%rdx), %mm0
pavgb (%rdx,%r9), %mm1
pavgb (%r10), %mm0
pavgb (%r10,%r9), %mm1
movq %mm0, (%rdi)
movq %mm1, (%rdi,%r8)
leaq (%rsi,%r8,2), %rsi
leaq (%rdx,%r9,2), %rdx
leaq (%r10,%r9,2), %r10
leaq (%rdi,%r8,2), %rdi
subl $2, %ecx
jg 1b
ret
";

/// OPT-X64 MMXWARM: the MMX row-averaging loop takes a warm loop head (its
/// back edge branches past the first instruction's MMX run prologue), and a loop with an EMMS
/// does not.
#[test]
fn mmx_warm_skips_the_run_prologue() {
    use std::sync::atomic::Ordering::SeqCst;
    use vmmate_x86::jit::MMX_WARM_HEADS;
    let _g = testkit::lock();
    let avg_loop = testkit::assemble(MMX_AVG_LOOP).expect("assemble").text;
    let base = Config {
        mmx_lazy: true,
        ..Config::default()
    };
    let cold = words_of(&avg_loop, base);
    let h0 = MMX_WARM_HEADS.load(SeqCst);
    let warm = words_of(
        &avg_loop,
        Config {
            mmx_warm: true,
            ..base
        },
    );
    let h1 = MMX_WARM_HEADS.load(SeqCst);
    eprintln!("MMX row-averaging loop: {cold} host words, {warm} with MMXWARM");
    assert!(h1 > h0, "avg loop: no warm head");
    // (NZCV-CARRIER forced: the warm head's suspend check exits through its own stub, five cold
    // words, since the entry's writes the carrier's record form; the loop's words grow by 3 as
    // without it)
    let carrier =
        std::env::var("VMMATE_X86_LEVERS_FORCE").is_ok_and(|v| v.contains("nzcv_carrier"));
    let budget = if carrier { 8 } else { 3 };
    assert!(warm <= cold + budget, "avg loop: {cold} -> {warm} words");
    // paddw %mm1,%mm0; emms; jmp (its own entry)
    let emms: &[u8] = &[0x0f, 0xfd, 0xc1, 0x0f, 0x77, 0xeb, 0xf9, 0xc3];
    words_of(
        emms,
        Config {
            mmx_warm: true,
            ..base
        },
    );
    assert_eq!(
        MMX_WARM_HEADS.load(SeqCst),
        h1,
        "a loop with EMMS took a warm head"
    );
    // (a block that checks its bytes at every entry takes none: a back edge past the check
    // would keep running a changed loop)
    let h2 = MMX_WARM_HEADS.load(SeqCst);
    words_of(
        &avg_loop,
        Config {
            mmx_warm: true,
            given_up_checks: true,
            check_every_block: true,
            ..base
        },
    );
    assert_eq!(
        MMX_WARM_HEADS.load(SeqCst),
        h2,
        "a block that checks its bytes took a warm head"
    );
    // (OPT-X64 MMXR: the loop's values stay in their pool registers across its loads and
    // stores, written back at the back edge)
    let r0 = vmmate_x86::jit::MMXR_RETRIES.load(SeqCst);
    let full = Config {
        mmxv: true,
        mmxwb: true,
        mmxr: true,
        statemap: true,
        ..base
    };
    let wb = words_of(
        &avg_loop,
        Config {
            mmxr: false,
            ..full
        },
    );
    let mr = words_of(&avg_loop, full);
    let both = words_of(
        &avg_loop,
        Config {
            mmx_warm: true,
            ..full
        },
    );
    eprintln!(
        "MMX row-averaging loop: {wb} host words with MMXWB, {mr} with MMXR, {both} with both"
    );
    assert_eq!(
        vmmate_x86::jit::MMXR_RETRIES.load(SeqCst),
        r0,
        "avg loop: MMXR translated again without"
    );
    assert!(mr < wb, "avg loop: MMXR {wb} -> {mr} words");
}

/// OPT-X64 MMXV: host words of the 4x4 MMX butterfly block with lazy doubles,
/// without and with `Config::mmxv` (the plan's target: about 225 -> 150).
#[test]
fn mmxv_shrinks_mmx_butterfly() {
    let _g = testkit::lock();
    let butterfly = testkit::assemble(MMX_BUTTERFLY).expect("assemble").text;
    for bits32 in [false, true] {
        let base = Config {
            mmx_lazy: true,
            bits32,
            ..Config::default()
        };
        let (lazy, v) = (
            words_of(&butterfly, base),
            words_of(&butterfly, Config { mmxv: true, ..base }),
        );
        let wb = words_of(
            &butterfly,
            Config {
                mmxv: true,
                mmxwb: true,
                ..base
            },
        );
        eprintln!(
            "bits32 {bits32}: MMX butterfly block {lazy} host words lazy, {v} with MMXV, {wb} with MMXWB"
        );
        assert!(v <= 150, "bits32 {bits32}: {lazy} -> {v} words");
        assert!(wb <= 115, "bits32 {bits32}: MMXWB {v} -> {wb} words");
        // (OPT-X64 MMXR: the sign/exponent marks merged into the flush, the run entry's write
        // kept)
        let r = words_of(
            &butterfly,
            Config {
                mmxv: true,
                mmxwb: true,
                mmxr: true,
                statemap: true,
                ..base
            },
        );
        eprintln!("bits32 {bits32}: MMX butterfly block {r} host words with MMXR");
        assert!(r < wb, "bits32 {bits32}: MMXR {wb} -> {r} words");
    }
    // TGAP-R84's mmx_mixed loop (tests/engine/tgap.c k_mmx):
    // PADDW, PMULLW, PUNPCKLBW, PACKUSWB and PSADBW twice, DEC ECX, JNZ to its own entry
    let mut tgap: Vec<u8> = [
        [0x0f, 0xfd, 0xc1],
        [0x0f, 0xd5, 0xd1],
        [0x0f, 0x60, 0xdf],
        [0x0f, 0x67, 0xe1],
        [0x0f, 0xf6, 0xe9],
    ]
    .repeat(2)
    .concat();
    tgap.extend([0xff, 0xc9, 0x75, 0x100u16.wrapping_sub(34) as u8, 0xc3]);
    for bits32 in [false, true] {
        let base = Config {
            mmx_lazy: true,
            avxq: vmmate_x86::jit::AVXQ_ALL,
            bits32,
            ..Config::default()
        };
        let (lazy, v, wb) = (
            words_of(&tgap, base),
            words_of(&tgap, Config { mmxv: true, ..base }),
            words_of(
                &tgap,
                Config {
                    mmxv: true,
                    mmxwb: true,
                    ..base
                },
            ),
        );
        eprintln!(
            "bits32 {bits32}: TGAP mmx_mixed loop {lazy} host words lazy, {v} with MMXV, {wb} with MMXWB"
        );
        assert!(
            wb <= v,
            "bits32 {bits32}: TGAP mmx_mixed MMXWB {v} -> {wb} words"
        );
        assert!(
            v < lazy,
            "bits32 {bits32}: TGAP mmx_mixed {lazy} -> {v} words"
        );
        // (OPT-X64 MMXLOOP: the warm head keeps the loop's MMX copies in their pool registers,
        // so the loop body loads none of them; the block's words grow by the cold path's loads
        // and the back edge's moves)
        let warm = Config {
            mmxv: true,
            mmxwb: true,
            mmxr: true,
            mmx_warm: true,
            statemap: true,
            nzcv_carrier: true,
            ..base
        };
        let h0 = vmmate_x86::jit::MMX_LOOP_HEADS.load(std::sync::atomic::Ordering::SeqCst);
        let (w, l) = (
            words_of(&tgap, warm),
            words_of(
                &tgap,
                Config {
                    mmx_loop: true,
                    ..warm
                },
            ),
        );
        let h1 = vmmate_x86::jit::MMX_LOOP_HEADS.load(std::sync::atomic::Ordering::SeqCst);
        eprintln!("bits32 {bits32}: TGAP mmx_mixed MMXWARM {w} words, {l} with MMXLOOP");
        // (the test window lies above 4 GiB, so i386 decoding wraps the back edge's target: no
        // self-loop there)
        if bits32 {
            continue;
        }
        assert!(
            h1 > h0,
            "bits32 {bits32}: TGAP mmx_mixed took no MMXLOOP head"
        );
        assert!(
            l <= w + 8,
            "bits32 {bits32}: TGAP mmx_mixed MMXLOOP {w} -> {l} words"
        );
    }
}

/// XPERF-MMXLAZY: FXRSTOR after lazy MMX writes leaves nothing stale. The restored
/// registers are plain doubles (another image: an x87 stack of four), so the x87 code after it,
/// per op or as an x87_f64 run, computes on them natively: as many x87 helper calls as the eager
/// path, and the interpreter's results. (A bit left set would cost every lazy arm a helper call
/// at its first x87 prologue: the per-op FLD, or the FSTP after the f64 run.)
#[test]
fn lazy_fxrstor_leaves_nothing_stale() {
    use std::sync::atomic::Ordering;
    use vmmate_x86::jit::{HELPER_PROFILE, helper_profile};
    let _g = testkit::lock();
    HELPER_PROFILE.store(true, Ordering::SeqCst);
    let x87_helpers = || {
        helper_profile()
            .iter()
            .filter(|(k, _)| k.starts_with("X87"))
            .map(|e| e.1)
            .sum::<u64>()
    };
    let body = "fninit; fldl 0x40(%rsi); fldl 0x48(%rsi); fldl 0x50(%rsi); fldl 0x58(%rsi); \
        fxsave 0x400(%rdi); emms; movq 0x60(%rsi),%mm0; paddw %mm1,%mm0; psubw %mm2,%mm3; \
        pxor %mm4,%mm5; pmullw %mm6,%mm7; fxrstor 0x400(%rdi); fld %st(0); fadd %st(2),%st(0); \
        fmul %st(3),%st(0); fsub %st(1),%st(0); fstpl 0x80(%rdi); fstpl 0x88(%rdi)";
    let obj = assemble(&[("t".to_string(), body.to_string())]);
    let mut data = vec![0u8; 4096];
    for (k, v) in [1.5f64, 2.25, -3.0, 0.75].iter().enumerate() {
        data[0x40 + 8 * k..0x48 + 8 * k].copy_from_slice(&v.to_le_bytes());
    }
    data[0x60..0x68].copy_from_slice(&0x0123_4567_89ab_cdefu64.to_le_bytes());
    let case = Case {
        name: "t",
        code: obj.func("t"),
        data: &data,
        snap: testkit::random_snap(&mut Rng(5), data.len() as u64),
        flag_mask: fl::ARITH,
    };
    let want = testkit::run_emulated(&case, Mode::Interp, Config::default()).expect("interp");
    let engine = Config {
        x87_carry: true,
        x87_pe_sticky: true,
        x87_vcache: true,
        x87_screen_run: true,
        x87_f64: true,
        ..Config::default()
    };
    for (name, base) in [("plain", Config::default()), ("x87 levers", engine)] {
        let mut helpers = Vec::new();
        for mmx_lazy in [false, true] {
            let before = x87_helpers();
            let mut got =
                testkit::run_emulated(&case, Mode::Jit, Config { mmx_lazy, ..base }).expect("jit");
            helpers.push(x87_helpers() - before);
            got.0.mxcsr = (got.0.mxcsr & !testkit::NO_DE & !0x3f) | (want.0.mxcsr & 0x3f);
            let at = FXSAVE_AT + 24;
            got.1[at] = (got.1[at] & !0x3f) | (want.1[at] & 0x3f);
            let d = testkit::diff(&want, &got, fl::ARITH);
            assert!(
                d.is_empty(),
                "{name}, mmx_lazy {mmx_lazy}: differs from the interpreter:\n{d}"
            );
        }
        assert_eq!(
            helpers[1], helpers[0],
            "{name}: x87 helper calls, lazy against eager (a stale bit FXRSTOR left)"
        );
    }
}

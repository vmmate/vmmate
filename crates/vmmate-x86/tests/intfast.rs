//! OPT-X64 BLENDM and INTFAST (Config::blend_mask and Config::int_fast), tier
//! 1: immediate blends as MOVI + BIT; TZCNT/LZCNT/POPCNT with dead flags in place; DIV r/m32
//! with EDX zero as one 32-bit UDIV. The interpreter (the oracle) against the JIT with each
//! switch on and off, under the engine's levers, from random states (EDX zero, nonzero, a
//! quotient that overflows, a zero divisor: #DE alike); and the TRANSLATOR-GAP kernels' shapes
//! take fewer words. x64.

use vmmate_x86::Mode;
use vmmate_x86::jit::{self, Config, Jit};
use vmmate_x86::testkit::{self, Case, Rng};

const ENGINE: &str =
    "every,ic,fault_flags,x87_t1,dispatch2,avxq,statemap,flags2,ywb,shuf1,flagx,shuf2";

/// The engine's default-on switches as levers (xtajit config_from_env; units, regions, inline
/// calls, the NZCV carrier and the MMX levers with them), for the divisions' tails.
const ENGINE_ALL: &str = "every,ic,region,unit,callinl,callinl_unit,callinl_x87,fault_flags,\
     split_lock_exact,x87_t1,dispatch2,avxq,statemap,flags2,ywb,shuf1,shuf2,flagx,nzcv_carrier,\
     addr32fold,calllit,ringfault,t2poll,t2retfwd,mmx_lazy,mmxv,mmxwb,rmw_pend,narrow,repchunk,\
     maddkeep,simdlower,blendm";

fn cfg(levers: &str, on: bool) -> Config {
    let mut c = Config::default()
        .with_levers(levers)
        .unwrap_or_else(|| panic!("unknown lever in {levers}"));
    c.blend_mask = on;
    c.int_fast = on;
    c
}

fn check(src: &str, name: &str, seeds: u64, salt: u64) -> Vec<String> {
    check_in(src, name, seeds, salt, &["", ENGINE])
}

fn check_in(src: &str, name: &str, seeds: u64, salt: u64, sets: &[&str]) -> Vec<String> {
    let obj = testkit::assemble(src).expect("assemble");
    let code = obj.func("p");
    let mut failures = Vec::new();
    for seed in 0..seeds {
        let mut rng = Rng(0x5eed_b1e0 ^ (salt << 8) ^ seed);
        let data: Vec<u8> = (0..4096).map(|_| rng.u64() as u8).collect();
        let snap = testkit::random_snap(&mut rng, data.len() as u64);
        let case = Case {
            name,
            code,
            data: &data,
            snap,
            flag_mask: 0,
        };
        let want = testkit::run_emulated(&case, Mode::Interp, Config::default());
        for &lv in sets {
            for on in [false, true] {
                let got = testkit::run_emulated(&case, Mode::Jit, cfg(lv, on));
                let d = match (&want, &got) {
                    (Ok(w), Ok(g)) => testkit::diff(w, g, 0),
                    (Err(w), Err(g)) if w == g => String::new(),
                    (w, g) => format!(
                        "interpreter {:?} JIT {:?}",
                        w.as_ref().err(),
                        g.as_ref().err()
                    ),
                };
                if !d.is_empty() {
                    failures.push(format!("{name} seed {seed} levers {lv:?} on {on}:\n{d}"));
                }
            }
        }
    }
    failures
}

fn verdict(failures: Vec<String>) {
    assert!(
        failures.is_empty(),
        "{} differences:\n{}",
        failures.len(),
        failures[..failures.len().min(4)].join("\n")
    );
}

/// Every immediate of BLENDPS, BLENDPD and PBLENDW, register and memory second operands, the
/// destination also the source.
#[test]
fn blends_match_the_interpreter() {
    jit::fault::install_guest_faults();
    let _g = testkit::lock();
    let mut failures = Vec::new();
    for imm in 0..256u32 {
        let src = format!(
            "_p:\npblendw ${imm},%xmm1,%xmm0\npblendw ${imm},(%rsi),%xmm2\n\
             blendps ${},%xmm3,%xmm4\nblendps ${},16(%rsi),%xmm5\n\
             blendpd ${},%xmm6,%xmm7\nblendpd ${},%xmm8,%xmm8\n\
             pblendw ${imm},%xmm9,%xmm9\npblendw ${imm},%xmm0,%xmm10\n_e:\n",
            imm & 15,
            imm >> 4,
            imm & 3,
            imm >> 6
        );
        failures.extend(check(&src, "blend", 2, imm as u64));
    }
    verdict(failures);
}

/// TZCNT/LZCNT/POPCNT of 16, 32 and 64 bits from registers and memory, into another register,
/// the source itself, a 16-bit register and memory; with the flags dead (overwritten by a CMP)
/// and live (read by SETcc and ADC).
#[test]
fn counts_match_the_interpreter() {
    jit::fault::install_guest_faults();
    let _g = testkit::lock();
    let mut failures = Vec::new();
    for (n, op) in ["tzcnt", "lzcnt", "popcnt"].iter().enumerate() {
        let src = format!(
            "_p:\nxor %r8d,%r8d\n{op}l %eax,%ecx\n{op}q %rbx,%rdx\n{op}l %r12d,%r12d\n\
             {op}w %di,%r9w\n{op}l (%rsi),%r10d\n{op}q 8(%rsi),%r11\ncmp %r12,%r13\n\
             {op}l %eax,%r14d\nsetz %r8b\nadc $0,%r8\n{op}q %r15,%r15\nsetc %r8b\n_e:\n"
        );
        failures.extend(check(&src, op, 8, 0x100 + n as u64));
    }
    verdict(failures);
}

/// DIV/IDIV r/m32 after XOR EDX,EDX and CDQ, with EDX left as the random state gives it (a
/// wide dividend, often #DE), by a register, by EDX and EAX themselves, by memory, and by
/// zero.
#[test]
fn divides_match_the_interpreter() {
    jit::fault::install_guest_faults();
    let _g = testkit::lock();
    let mut failures = Vec::new();
    for (n, tail) in [
        "xor %edx,%edx\ndivl %ecx\nxor %edx,%edx\ndivl (%rsi)\nxor %edx,%edx\ndivl %eax",
        "xor %edx,%edx\nor $1,%ebx\ndivl %ebx\nmov %eax,%ecx\ncdq\nor $3,%ecx\nidivl %ecx",
        "or $1,%ecx\ndivl %ecx",
        "shr $1,%edx\nor $0x80000000,%ecx\ndivl %ecx",
        "mov $1,%edx\ndivl %edx",
        "xor %edx,%edx\nxor %ecx,%ecx\ndivl %ecx",
        "cdq\nidivl 4(%rsi)\nxor %edx,%edx\nmov $7,%ebx\ndivl %ebx",
    ]
    .iter()
    .enumerate()
    {
        let src = format!("_p:\n{tail}\n_e:\n");
        failures.extend(check_in(
            &src,
            "div",
            12,
            0x200 + n as u64,
            &["", ENGINE, ENGINE_ALL],
        ));
    }
    verdict(failures);
}

/// Config::int_fast (DIV/IDIV with their rare paths out of line, IDIV r/m32 of a CDQ dividend as one
/// 32-bit SDIV): DIV/IDIV r/m32 and r/m64 at the edges: a zero divisor, INT_MIN / -1 (#DE),
/// INT_MIN / 1, negative dividends, a wide EDX/RDX whose quotient fits and one that overflows,
/// by EDX/RDX and EAX/RAX themselves and by memory; with a flag producer before and flags read
/// after a second one, and two divisions in a block (two tails).
#[test]
fn edge_divides_match_the_interpreter() {
    jit::fault::install_guest_faults();
    let _g = testkit::lock();
    let mut failures = Vec::new();
    for (n, tail) in [
        "mov $0x80000000,%eax\ncdq\nmov $-1,%ecx\nidivl %ecx",
        "mov $0x80000000,%eax\ncdq\nmov $1,%ecx\nidivl %ecx",
        "mov $0x80000000,%eax\ncdq\nmov $-1,%ecx\nidivl (%rsi)",
        "mov %ebx,%eax\ncdq\nidivl %ecx",
        "mov %ebx,%eax\nor $0x80000000,%eax\ncdq\nor $5,%ecx\nidivl %ecx",
        "cdq\nxor %ecx,%ecx\nidivl %ecx",
        "mov $-1,%edx\nmov $5,%eax\nmov $-3,%ecx\nidivl %ecx",
        "mov $-1,%edx\nmov $5,%eax\nmov $3,%ecx\nidivl %ecx",
        "mov $1,%edx\nmov $3,%ecx\nidivl %ecx",
        "cdq\nidivl %eax",
        "cdq\nidivl %edx",
        "mov $2,%edx\nmov $5,%ecx\ndivl %ecx",
        "mov $2,%edx\nmov $2,%ecx\ndivl %ecx",
        "cqto\nidivq %rcx",
        "cqto\nidivq 8(%rsi)",
        "cqto\nidivq %rax",
        "mov %rbx,%rax\nbts $63,%rax\ncqto\nor $7,%rcx\nidivq %rcx",
        "movabs $0x8000000000000000,%rax\ncqto\nmov $-1,%rcx\nidivq %rcx",
        "movabs $0x8000000000000000,%rax\ncqto\nmov $1,%rcx\nidivq %rcx",
        "cqto\nxor %ecx,%ecx\nidivq %rcx",
        "mov $1,%edx\nmov $3,%ecx\nidivq %rcx",
        "xor %edx,%edx\ndivq %rcx",
        "xor %edx,%edx\ndivq 8(%rsi)",
        "xor %edx,%edx\nxor %ecx,%ecx\ndivq %rcx",
        "or $1,%rcx\nmov %rcx,%rdx\nshr $1,%rdx\ndivq %rcx",
        "mov %rcx,%rdx\ndivq %rcx",
        "cqto\ndivq %rdx",
        "cmp %r8,%r9\nxor %edx,%edx\nor $1,%ecx\ndivl %ecx\ncmp %r10,%r11\nsetc %r12b\nadc $0,%r13\n\
         mov %ebx,%eax\ncdq\nor $1,%ecx\nidivl %ecx\nadd %r14,%r15\nsetz %r12b",
        "sub %r8,%r9\ncqto\nidivq %rcx\nmov %r9,%r10\nxor %edx,%edx\ndivl %ecx",
    ]
    .iter()
    .enumerate()
    {
        let src = format!("_p:\n{tail}\n_e:\n");
        failures.extend(check_in(
            &src,
            "div edge",
            12,
            0x400 + n as u64,
            &["", ENGINE, ENGINE_ALL],
        ));
    }
    verdict(failures);
}

/// With the switch, the common case of DIV/IDIV r/m32 and r/m64 (EDX/RDX zero,
/// CDQ/CQO's) is straight-line code: no branch from the division to the next instruction's
/// first word (the LEA after it), and every branch before it goes forward past that word (to
/// the out-of-line paths).
#[test]
fn division_hot_paths_fall_through() {
    jit::fault::install_guest_faults();
    let _g = testkit::lock();
    let is_branch = |w: u32| {
        w & 0x7c00_0000 == 0x1400_0000
            || w & 0xff00_0010 == 0x5400_0000
            || w & 0x7e00_0000 == 0x3400_0000
            || w & 0x7e00_0000 == 0x3600_0000
    };
    let fwd19 = |w: u32| (((w >> 5) & 0x7ffff) as i32) << 13 >> 13;
    // (source, the division's word: UDIV/SDIV with its size bit), the levers
    for ((src, div), levers) in [
        ("xor %edx,%edx\ndivl %ecx", 0x1ac0_0800u32),
        ("mov %ebx,%eax\ncltd\nidivl %ecx", 0x1ac0_0c00),
        ("xor %edx,%edx\ndivq %rcx", 0x9ac0_0800),
        ("cqto\nidivq %rcx", 0x9ac0_0c00),
        ("xor %edx,%edx\ndivl (%rsi)", 0x1ac0_0800),
    ]
    .into_iter()
    .flat_map(|f| [(f, ENGINE), (f, ENGINE_ALL)])
    {
        let src = format!("_p:\n{src}\nlea 0x123(%rdi),%r9\nret\n_e:\n");
        let obj = testkit::assemble(&src).expect("assemble");
        let mut on = Jit::new(cfg(levers, true));
        let w = jit::codegen_words(&mut [&mut on], obj.func("p"));
        let w = w[0].as_ref().expect("translated");
        let u = w
            .iter()
            .position(|&x| x & 0xffe0_fc00 == div)
            .unwrap_or_else(|| panic!("{src}: no division word"));
        let lea = u + w[u..]
            .iter()
            .position(|&x| x & 0xff3f_fc00 == 0x9100_0000 | 0x123 << 10)
            .unwrap_or_else(|| panic!("{src}: no ADD #0x123 after the division"));
        assert!(
            lea - u <= 4,
            "{src}: {} words from the division to the next instruction",
            lea - u
        );
        assert!(
            !w[u..lea].iter().any(|&x| is_branch(x)),
            "{src}: a branch between the division and the next instruction: {:08x?}",
            &w[u..lea]
        );
        for (k, &x) in w[..u].iter().enumerate().rev().take(12) {
            if x & 0x7e00_0000 == 0x3400_0000 || x & 0xff00_0010 == 0x5400_0000 {
                assert!(
                    k as i64 + fwd19(x) as i64 > lea as i64,
                    "{src}: the branch at word {k} ({x:08x}) lands at or before the next instruction"
                );
            }
        }
    }
}

/// XOR and SUB of a register with itself, 8 to 64 bits, with the flags live (SETcc, ADC, a
/// later SBB) and dead, and the DIV that follows a zeroing XOR.
#[test]
fn self_zeroing_matches_the_interpreter() {
    jit::fault::install_guest_faults();
    let _g = testkit::lock();
    let mut failures = Vec::new();
    for (n, op) in ["xor", "sub"].iter().enumerate() {
        let src = format!(
            "_p:\n{op}l %edx,%edx\nsetz %al\nsetp %bl\nadc $5,%ecx\n{op}q %r8,%r8\nsets %r9b\n\
             sbb $0,%r10\n{op}w %r11w,%r11w\nsetz %r12b\n{op}b %r13b,%r13b\nseto %r14b\n\
             {op}l %esi,%esi\nor $1,%ecx\n{op}l %edx,%edx\nmovl %ebx,%eax\ndivl %ecx\n\
             {op}q %r15,%r15\nadc %r15,%rbx\n{op}l %edi,%edi\n_e:\n"
        );
        failures.extend(check(&src, op, 8, 0x300 + n as u64));
    }
    verdict(failures);
}

/// The TRANSLATOR-GAP kernels' shapes (k_popcnt_lzcnt, the blends of k_sse41) take fewer words
/// with the switches, and k_div32's DIV gets a 32-bit UDIV (its fast path; the 64-bit one stays
/// for a nonzero EDX, so it takes more words in all).
#[test]
fn gap_kernels_take_fewer_words() {
    jit::fault::install_guest_faults();
    let _g = testkit::lock();
    for (src, min) in [
        (
            "_p:\npopcntl %eax,%ecx\nlzcntl %ebx,%edx\ntzcntl %eax,%ecx\nandnl %eax,%ebx,%edx\n\
             popcntl %eax,%ecx\nlzcntl %ebx,%edx\ntzcntl %eax,%ecx\ncmp %eax,%ebx\nret\n_e:\n",
            10,
        ),
        (
            "_p:\nblendps $5,%xmm1,%xmm4\npblendw $0x33,%xmm1,%xmm5\nret\n_e:\n",
            2,
        ),
    ] {
        let obj = testkit::assemble(src).expect("assemble");
        let (mut off, mut on) = (Jit::new(cfg(ENGINE, false)), Jit::new(cfg(ENGINE, true)));
        let w = jit::codegen_words(&mut [&mut off, &mut on], obj.func("p"));
        let n = |x: &Option<Vec<u32>>| x.as_ref().expect("translated").len();
        let (a, b) = (n(&w[0]), n(&w[1]));
        assert!(
            b + min <= a,
            "{b} words with the switches, {a} without:\n{src}"
        );
    }
}

/// Config::int_fast on i386 (the engine's WoW64 config takes the same switch): DIV/IDIV r/m32 with
/// the CDQ and XOR EDX,EDX dividends, a wide EDX, a zero divisor and INT_MIN / -1, against the
/// interpreter. Runs where the window below 4 GiB can be mapped, on macOS in the signed runner.
mod runs {
    use vmmate_x86::Mode;
    use vmmate_x86::jit::{Config, fault};
    use vmmate_x86::testkit::{self, Case, Rng, Snap};

    #[test]
    fn i386_divides_match_the_interpreter() {
        if testkit::skip_i386() {
            return;
        }
        fault::install_guest_faults();
        let _g = testkit::lock();
        let mut failures = Vec::new();
        for (n, body) in [
            "xor %edx,%edx; divl %ecx; mov %ebx,%eax; cltd; idivl %ecx",
            "mov %ebx,%eax; cltd; idivl 4(%esi); xor %edx,%edx; divl (%esi)",
            "mov $0x80000000,%eax; cltd; mov $-1,%ecx; idivl %ecx",
            "mov $-1,%edx; mov $5,%eax; mov $-3,%ecx; idivl %ecx",
            "mov $2,%edx; mov $5,%ecx; divl %ecx",
            "or $1,%ecx; divl %ecx",
            "xor %ecx,%ecx; cltd; idivl %ecx",
        ]
        .iter()
        .enumerate()
        {
            let src = format!(
                ".code32
_p:
{}
_e:
",
                body.replace(
                    "; ", "
"
                )
            );
            let code = testkit::assemble(&src)
                .expect("assemble")
                .func("p")
                .to_vec();
            for seed in 0..8u64 {
                let mut rng = Rng(0x1d1f_0032 ^ (n as u64) << 8 ^ seed);
                let w = testkit::window32();
                let mut snap = Snap::default();
                for r in &mut snap.gpr {
                    *r = rng.u64() & 0xffff_ffff;
                }
                snap.gpr[4] = w.data + 0x8000;
                snap.gpr[3] = w.data;
                snap.gpr[6] = w.data + 0x400;
                snap.gpr[7] = w.data + 0x800;
                snap.rflags = 0x202;
                snap.mxcsr = 0x1f80;
                let data: Vec<u8> = (0..0x1000).map(|_| rng.u64() as u8).collect();
                let case = Case {
                    name: "div32",
                    code: &code,
                    data: &data,
                    snap,
                    flag_mask: 0,
                };
                let want = testkit::run_emulated32(&case, Mode::Interp, Config::default());
                for on in [false, true] {
                    let cfg = Config {
                        int_fast: on,
                        ..Config::default()
                    };
                    let got = testkit::run_emulated32(&case, Mode::Jit, cfg);
                    let d = match (&want, &got) {
                        (Ok(w), Ok(g)) => testkit::diff(w, g, 0),
                        (Err(w), Err(g)) if w == g => String::new(),
                        (w, g) => format!("{:?} / {:?}", w.as_ref().err(), g.as_ref().err()),
                    };
                    if !d.is_empty() {
                        failures.push(format!(
                            "{body} seed {seed} on {on}:
{d}"
                        ));
                    }
                }
            }
        }
        assert!(
            failures.is_empty(),
            "{}",
            failures.join(
                "
"
            )
        );
    }
}

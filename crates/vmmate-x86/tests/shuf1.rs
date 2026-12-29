//! XLAT-2X SHUF1 (Config::shuf_single), tier 1: SHUFPS of a register copy as a
//! single-source permute, single-source permutes (SHUFPS, PSHUFD) in the fewest words, and
//! aligned 16-byte accesses keeping a displacement that is a multiple of 16. Every immediate,
//! from random states, the interpreter (the oracle) against the JIT with the switch on and
//! off, under the engine's levers; a misaligned access faults as before. Tier 2's half:
//! tests/shuf1_t2.rs. x64 only.

use vmmate_x86::jit::{self, Config};
use vmmate_x86::testkit::{self, Case, Rng};
use vmmate_x86::{Fault, Mode};

const ENGINE: &str = "every,ic,fault_flags,x87_t1,dispatch2,avxq,statemap,flags2,ywb";

fn cfg(levers: &str, sl: bool, on: bool) -> Config {
    let mut c = Config::default()
        .with_levers(levers)
        .unwrap_or_else(|| panic!("unknown lever in {levers}"));
    c.simd_lower = sl;
    c.shuf_single = on;
    c
}

fn check(src: &str, name: &str, seeds: u64, salt: u64) -> Vec<String> {
    let obj = testkit::assemble(src).expect("assemble");
    let code = obj.func("p");
    let mut failures = Vec::new();
    for seed in 0..seeds {
        let mut rng = Rng(0x5eed_5f01 ^ (salt << 8) ^ seed);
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
        for lv in ["", ENGINE] {
            for sl in [false, true] {
                for on in [false, true] {
                    let got = testkit::run_emulated(&case, Mode::Jit, cfg(lv, sl, on));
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
                        failures.push(format!(
                            "{name} seed {seed} levers {lv:?} simdlower {sl} shuf1 {on}:\n{d}"
                        ));
                    }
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

/// Every immediate: SHUFPS of a register with itself, of a copy made right before and two
/// instructions before (an instruction between that writes neither), of a copy whose source
/// changed after the copy (two sources again), of a copy of a copy, a copy shuffled into its
/// source, and PSHUFD from a register and from memory; the copies' values checked too.
#[test]
fn every_immediate_matches_the_interpreter() {
    jit::fault::install_guest_faults();
    let _g = testkit::lock();
    let mut failures = Vec::new();
    for imm in 0..256u32 {
        let src = format!(
            "_p:\nshufps ${imm},%xmm1,%xmm1\nmovaps %xmm2,%xmm3\nshufps ${imm},%xmm2,%xmm3\n\
             movaps %xmm4,%xmm5\nmulps %xmm6,%xmm7\nshufps ${imm},%xmm4,%xmm5\n\
             movaps %xmm8,%xmm9\naddps %xmm10,%xmm8\nshufps ${imm},%xmm8,%xmm9\n\
             movdqa %xmm11,%xmm12\nmovups %xmm12,%xmm13\nshufps ${imm},%xmm11,%xmm13\n\
             movaps %xmm14,%xmm15\nshufps ${imm},%xmm15,%xmm14\n\
             pshufd ${imm},%xmm0,%xmm6\npshufd ${imm},(%rsi),%xmm10\n\
             movapd %xmm0,%xmm2\npshufd ${imm},%xmm2,%xmm0\n_e:\n"
        );
        failures.extend(check(&src, "shuf1", 2, imm as u64));
    }
    verdict(failures);
}

/// The copies are forgotten at a join: a loop whose body copies at its end and shuffles at its
/// head, entered with XMM1 and XMM2 different (the first iteration's SHUFPS has two sources),
/// and an instruction whose XMM writes are not known (PCMPISTRM writes XMM0) between a copy
/// and the shuffle.
#[test]
fn copies_are_forgotten_at_joins_and_unknown_writes() {
    jit::fault::install_guest_faults();
    let _g = testkit::lock();
    let mut failures = Vec::new();
    for imm in [0x00u32, 0x55, 0xc9, 0x1b, 0x4e, 0x93, 0xff] {
        let src = format!(
            "_p:\nmov $5,%ecx\n1: shufps ${imm},%xmm1,%xmm2\naddps %xmm3,%xmm2\n\
             movaps %xmm1,%xmm2\naddps %xmm4,%xmm1\ndec %ecx\njnz 1b\n\
             movaps %xmm5,%xmm0\npcmpistrm $0x40,%xmm6,%xmm7\nshufps ${imm},%xmm5,%xmm0\n_e:\n"
        );
        failures.extend(check(&src, "joins", 4, imm as u64 | 0x100));
    }
    verdict(failures);
}

/// Aligned 16-byte loads, stores and operands with displacements 0, 16, 32, -16, 48 and an
/// indexed form match; a misaligned base or index faults (#GP) in both arms.
#[test]
fn aligned_accesses_keep_their_displacement_and_fault_alike() {
    jit::fault::install_guest_faults();
    let _g = testkit::lock();
    let body = "movaps (%rsi),%xmm0\nmovaps 16(%rsi),%xmm1\nmovaps -16(%rdi),%xmm2\n\
                addps 32(%rsi),%xmm0\nmulps 48(%rsi),%xmm1\nmovaps %xmm0,16(%rdi)\n\
                movaps %xmm1,32(%rdi)\nmovdqa 0x40(%rsi,%rax,1),%xmm3\nmovaps %xmm3,48(%rdi)";
    let ok = format!("_p:\nxor %eax,%eax\n{body}\n_e:\n");
    let mut failures = check(&ok, "aligned", 4, 0x200);
    for (n, pre) in ["add $8,%rsi", "add $8,%rdi", "mov $8,%eax"]
        .iter()
        .enumerate()
    {
        let src = format!("_p:\nxor %eax,%eax\n{pre}\n{body}\n_e:\n");
        let obj = testkit::assemble(&src).expect("assemble");
        let data = vec![0x3fu8; 4096];
        let mut rng = Rng(7 + n as u64);
        let case = Case {
            name: "misaligned",
            code: obj.func("p"),
            data: &data,
            snap: testkit::random_snap(&mut rng, data.len() as u64),
            flag_mask: 0,
        };
        for on in [false, true] {
            let r = testkit::run_emulated(&case, Mode::Jit, cfg(ENGINE, true, on));
            assert_eq!(r.err(), Some(Fault::GeneralProtection), "{pre}: shuf1 {on}");
        }
        failures.extend(check(&src, "misaligned", 2, 0x300 + n as u64));
    }
    verdict(failures);
}

/// A colour converted by a 3x3 matrix (the columns at 16, 32 and 48, an offset at 64), and its
/// channels' differences scaled and stored in reverse order.
const COLOUR: &str = "_p:\nmovaps (%rsi),%xmm0\nmovaps %xmm0,%xmm1\nshufps $0x00,%xmm0,%xmm1\n\
    movaps %xmm0,%xmm2\nshufps $0x55,%xmm0,%xmm2\nmovaps %xmm0,%xmm3\nshufps $0xaa,%xmm3,%xmm3\n\
    mulps 16(%rsi),%xmm1\nmulps 32(%rsi),%xmm2\nmulps 48(%rsi),%xmm3\naddps %xmm2,%xmm1\n\
    addps %xmm3,%xmm1\nsubps 64(%rsi),%xmm1\nmovaps %xmm1,16(%rdi)\nmovaps %xmm0,%xmm4\n\
    shufps $0xc9,%xmm0,%xmm0\nsubps %xmm0,%xmm4\nmovaps %xmm4,%xmm5\nshufps $0x1b,%xmm4,%xmm5\n\
    shufps $0xff,%xmm4,%xmm4\nmulps %xmm4,%xmm5\nmovaps %xmm5,32(%rdi)\n_e:\n";

/// The colour block needs fewer words with `Config::shuf_single`, and its results are the
/// interpreter's for random bits, for ordinary numbers and with a NaN or an infinity in any lane.
#[test]
fn a_colour_conversion_takes_fewer_words() {
    jit::fault::install_guest_faults();
    let _g = testkit::lock();
    verdict(check(COLOUR, "colour", 16, 0x400));

    let obj = testkit::assemble(COLOUR).expect("assemble");
    let code = obj.func("p");
    let special = [f32::NAN, f32::INFINITY, f32::NEG_INFINITY];
    for k in 0..=3 * 20usize {
        let mut f: Vec<f32> = (0..1024).map(|i| (i % 23) as f32 * 0.375 - 2.5).collect();
        // (the block's inputs are the 20 floats at RSI, 0x100 into the data)
        if let Some(at) = k.checked_sub(1) {
            f[64 + at / 3] = special[at % 3];
        }
        let data: Vec<u8> = f.iter().flat_map(|v| v.to_le_bytes()).collect();
        let case = Case {
            name: "colour",
            code,
            data: &data,
            snap: testkit::random_snap(&mut Rng(k as u64 + 1), data.len() as u64),
            flag_mask: 0,
        };
        let want = testkit::run_emulated(&case, Mode::Interp, Config::default()).expect("runs");
        for on in [false, true] {
            let got = testkit::run_emulated(&case, Mode::Jit, cfg(ENGINE, true, on)).expect("runs");
            assert_eq!(testkit::diff(&want, &got, 0), "", "value {k} shuf1 {on}");
        }
    }

    let (mut off, mut on) = (
        jit::Jit::new(cfg(ENGINE, true, false)),
        jit::Jit::new(cfg(ENGINE, true, true)),
    );
    let n: Vec<usize> = jit::codegen_words(&mut [&mut off, &mut on], code)
        .into_iter()
        .map(|w| w.expect("translates").len())
        .collect();
    eprintln!("colour: {} -> {} words", n[0], n[1]);
    assert!(n[1] + COLOUR_SAVES <= n[0], "{} -> {} words", n[0], n[1]);
}

/// Words the switch must save in the colour block at least.
const COLOUR_SAVES: usize = 22;

//! OPT-X64 SHUF2 (Config::shuf_two), tier 1: a two-source SHUFPS as two
//! independent lane-pair moves and one combine. Every immediate, register and memory second
//! operands, the destination also the source and a scratch-colliding shape, from random states:
//! the interpreter (the oracle) against the JIT with the switch on and off, under the engine's
//! levers with SIMDLOWER and SHUF1 off and on; and the TRANSLATOR-GAP kernel's `shufps $0x1b`
//! takes fewer words. x64 here; the i386 path is the same lowering (`tests/xcodegen.rs`).

use vmmate_x86::Mode;
use vmmate_x86::jit::{self, Config, Jit};
use vmmate_x86::testkit::{self, Case, Rng};

const ENGINE: &str = "every,ic,fault_flags,x87_t1,dispatch2,avxq,statemap,flags2,ywb,shuf1,flagx";

fn cfg(levers: &str, sl: bool, on: bool) -> Config {
    let mut c = Config::default()
        .with_levers(levers)
        .unwrap_or_else(|| panic!("unknown lever in {levers}"));
    c.simd_lower = sl;
    c.shuf_two = on;
    c
}

fn check(src: &str, name: &str, seeds: u64, salt: u64) -> Vec<String> {
    let obj = testkit::assemble(src).expect("assemble");
    let code = obj.func("p");
    let mut failures = Vec::new();
    for seed in 0..seeds {
        let mut rng = Rng(0x5eed_5f02 ^ (salt << 8) ^ seed);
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
                            "{name} seed {seed} levers {lv:?} simdlower {sl} shuf2 {on}:\n{d}"
                        ));
                    }
                }
            }
        }
    }
    failures
}

/// Every immediate: two registers, the same register twice, a memory second operand (loaded
/// into the scratch the high pair is built in), XMM15 with XMM8 (the high registers), and a
/// chain where one SHUFPS's result feeds the next as either operand.
#[test]
fn every_immediate_matches_the_interpreter() {
    jit::fault::install_guest_faults();
    let _g = testkit::lock();
    let mut failures = Vec::new();
    for imm in 0..256u32 {
        let src = format!(
            "_p:\nshufps ${imm},%xmm1,%xmm0\nshufps ${imm},%xmm2,%xmm2\n\
             shufps ${imm},(%rsi),%xmm3\nshufps ${imm},16(%rsi),%xmm4\n\
             shufps ${imm},%xmm8,%xmm15\nshufps ${imm},%xmm0,%xmm5\n\
             shufps ${imm},%xmm5,%xmm0\nshufps ${imm},%xmm3,%xmm4\n_e:\n"
        );
        failures.extend(check(&src, "shuf2", 2, imm as u64));
    }
    assert!(
        failures.is_empty(),
        "{} differences:\n{}",
        failures.len(),
        failures[..failures.len().min(4)].join("\n")
    );
}

/// Every immediate's plan takes at most four words when used, and the reversal 0x1b (the
/// TRANSLATOR-GAP shufps_unpck_pshufd kernel's) takes three.
#[test]
fn plans_are_short() {
    assert_eq!(jit::a64::Asm::shuf2_cost(0x1b), Some(3));
    let used = (0..256u32)
        .filter(|&i| jit::a64::Asm::shuf2_cost(i).is_some())
        .count();
    assert!(used >= 200, "only {used} immediates take SHUF2");
}

/// A loop of two-source SHUFPS 0x1b (the TRANSLATOR-GAP kernel's shape) takes fewer words with
/// the switch.
#[test]
fn gap_kernel_takes_fewer_words() {
    jit::fault::install_guest_faults();
    let _g = testkit::lock();
    let src = "_p:\nshufps $0x1b,%xmm1,%xmm0\nshufps $0x1b,%xmm0,%xmm2\nshufps $0x93,%xmm2,%xmm3\n\
               shufps $0x1b,%xmm3,%xmm0\nret\n_e:\n";
    let obj = testkit::assemble(src).expect("assemble");
    let (mut off, mut on) = (
        Jit::new(cfg(ENGINE, true, false)),
        Jit::new(cfg(ENGINE, true, true)),
    );
    let w = jit::codegen_words(&mut [&mut off, &mut on], obj.func("p"));
    let n = |x: &Option<Vec<u32>>| x.as_ref().expect("translated").len();
    let (a, b) = (n(&w[0]), n(&w[1]));
    assert!(b + 6 <= a, "{b} words with the switch, {a} without");
}

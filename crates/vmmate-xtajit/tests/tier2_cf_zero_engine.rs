//! Tier 2 known-zero CF (tier 2 alone, 5 seeds): a CMOVcc or SETcc that
//! reads CF right after a TEST, at a region node whose only live flag is CF (tier 2's
//! `Fs::CfOnly(Cf::Zero)`). Tier 2 tested the known-zero CF as XZR with the immediate form of
//! SUBS, where register 31 is SP: `cmp sp, #0`, so CF read as 1. Each seed's instruction pair
//! runs in a hot loop under tier 2 alone, tier 2 with the levers, and the engine's own
//! configuration (x64_config), and must end as the interpreter does.

use vmmate_x86::Mode;
use vmmate_x86::jit::{Config, tier2_log, tier2_stats};
use vmmate_x86::testkit::{self, Case, Snap};

/// CF PF AF ZF SF OF.
const ARITH_FLAGS: u64 = 0x8d5;

/// (seed, its TEST and the reader, the reader's destination). The loop adds the destination
/// into r13, an ADD that writes every flag, so CF is the only flag live at the reader.
const SEEDS: &[(u64, &str, &str)] = &[
    (1795944399025, "testw %ax,%r8w; cmovbl %r9d,%r10d", "%r10"),
    (1795944408780, "testq %rsi,0x68(%rbx); setb %r11b", "%r11"),
    (1795944411341, "testq %r10,%rcx; cmovael %ecx,%r12d", "%r12"),
    (1795944414105, "testl %r9d,%esi; cmovbl %r9d,%r12d", "%r12"),
    (1795944425275, "testq %r8,%rcx; setb %r12b", "%r12"),
];

fn kernel(pair: &str, dst: &str) -> Vec<u8> {
    let body = format!(
        "mov $3000,%r15d; 1: {pair}; add {dst},%r13; dec %r15d; jnz 1b; mov %r13,0xf00(%rbx)"
    );
    let src = format!(".text\n_p:\n{}\n_e:\n", body.replace("; ", "\n"));
    testkit::assemble(&src)
        .expect("assemble")
        .func("p")
        .to_vec()
}

fn case<'a>(code: &'a [u8], data: &'a [u8]) -> Case<'a> {
    let w = testkit::window();
    let mut s = Snap {
        rflags: 0x203,
        mxcsr: 0x1f80,
        ..Snap::default()
    };
    s.gpr[0] = 0x00f3;
    s.gpr[1] = 0x0000_00b8_0000_0000;
    s.gpr[3] = w.data;
    s.gpr[4] = w.data + 0x8000;
    s.gpr[6] = 0x5a5a_0000_0000_0001;
    s.gpr[8] = 0x0f0c;
    s.gpr[9] = 0x9b;
    s.gpr[10] = 0xdf;
    s.gpr[11] = 0x40;
    s.gpr[12] = 0x0b88;
    Case {
        name: "tier2_cf_zero",
        code,
        data,
        snap: s,
        flag_mask: ARITH_FLAGS,
    }
}

fn tier2(levers: &str) -> Config {
    let mut c = Config::default()
        .with_levers(levers)
        .unwrap_or_else(|| panic!("unknown lever in {levers}"));
    c.tier2 = 2;
    c
}

#[test]
fn class_b_seeds_read_a_known_zero_cf_as_zero() {
    vmmate_x86::jit::fault::install_guest_faults();
    let _g = testkit::lock();
    let mut data = vec![0u8; 0x1000];
    data[0x68..0x70].copy_from_slice(&0x00ff_0000_0000_0000u64.to_le_bytes());
    let cfgs = [
        ("t2", tier2("")),
        ("t2-levers", tier2("every,ic,fault_flags,x87_t1")),
        ("engine", vmmate_xtajit::x64_config()),
    ];
    for &(seed, pair, dst) in SEEDS {
        let code = kernel(pair, dst);
        let c = case(&code, &data);
        let want = testkit::run_emulated(&c, Mode::Interp, Config::default()).expect("interp");
        for (name, cfg) in &cfgs {
            let before = tier2_stats().regions;
            let got = testkit::run_emulated(&c, Mode::Jit, *cfg).expect("jit");
            assert!(
                tier2_stats().regions > before,
                "seed {seed} {name}: no region\n{:#?}",
                tier2_log()
            );
            let d = testkit::diff(&want, &got, ARITH_FLAGS);
            assert!(d.is_empty(), "seed {seed} ({pair}) {name}: {d}");
        }
    }
}

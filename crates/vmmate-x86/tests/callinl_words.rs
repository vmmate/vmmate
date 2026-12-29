//! Word-for-word pin, in its own test binary: the fixed address it places code at
//! must be free, which the other CALLINL tests' code caches do not leave it in one process.

use vmmate_x86::jit::Config;

#[path = "callinl_cases/mod.rs"]
mod cases;
use cases::{CASES, LEVERS, code};

fn levers(names: &str) -> Config {
    Config::default()
        .with_levers(names)
        .unwrap_or_else(|| panic!("unknown lever in {names}"))
}

/// With CALLINL-U and CALLINL-X87 off (`Config::default()`'s), each case's entry
/// translation (x64) is word for word the code main generated (aa440f56ea, captured on the
/// MacBook Air M2; "x87 miss", "x87 hit" and "ymm" recaptured for the NaN screens, which
/// differ only by FMAX becoming CMHI+BIT (x87) and FCMEQ+BSL (defer); "x87 hit" (GOLDEN[13])
/// recaptured for the UE-unmasked FST/FSTP m64 check, which adds a TBZ on CW.UM on the
/// m64 store path plus its cold St64Ue tail; the case reaches fstpl only under the call_cont
/// lever sets) under every lever set, with the unit tier off and on (CALLINL off). The code
/// sits at one fixed address so the words do not depend on a mapping's place. On another host
/// class (the probe's digest differs: other host features) the pin is skipped with a note.
mod main_words {
    use super::{CASES, code, levers};
    use vmmate_x86::jit::{self, Config, Jit, UNIT_CAP_DEFAULT};
    use vmmate_x86::testkit;

    const AT: u64 = 0x7e_0000_0000;

    /// (the probe: `add %rax,%rbx; ret` under Config::default(); then one digest per case of
    /// CASES, then per X87 snippet). Digests 3, 9, 10 were recaptured for the cold
    /// dead-exit X17 immediate tags under `flags2` + `fault_flags`: `mov x17, #0x8000`
    /// (`EXIT_CODE_DEAD`) on the dead-entry safe-point stubs of "ret imm16 >= 256" (GOLDEN[3])
    /// and "flags in" (GOLDEN[10]), and `orr x17, x17, #0x8000000000000001`
    /// (`EXIT_LINK | EXIT_LINK_DEAD`) on the dead-callee unlinked call-slot stub of "flags out"
    /// (GOLDEN[9]).
    const GOLDEN: &[u64] = &[
        0x7e47_13ee_be37_fb08,
        0x9e3b_df32_f195_4253,
        0x25ac_7c99_a5b1_6a73,
        0xfaad_de0e_e77c_ef09,
        0xda27_8f2e_3cdd_e042,
        0xc04b_fa92_eb58_7ae6,
        0xc04b_fa92_eb58_7ae6,
        0xeec6_c2e1_ba5d_268a,
        0x5812_12ff_4b6e_a896,
        0xbfa0_bb32_84af_f3d6,
        0x1333_083f_15cc_b1f6,
        0xde08_1f4e_6f60_335a,
        0x57c2_7625_1436_3e7d,
        0x32bb_bdf1_1777_7009,
        0xb5a6_6904_42e1_b773,
        0xe02e_5fbf_7440_95fc,
        0xe581_fd10_bae4_6709,
        0x2361_c95a_417f_47d6,
        0x9322_5fcc_a071_ae51,
    ];

    /// x87 leaves (not inlined on main: inl_leaf refuses x87).
    const X87: &[(&str, &str)] = &[
        (
            "mov $3,%ecx; 1: call Lx; dec %ecx; jnz 1b",
            "Lx: fldl (BX); fmull 8(BX); fstpl 16(BX); ret",
        ),
        (
            "fld1; 1: call Lx; dec %ecx; jnz 1b; fstp %st(0)",
            "Lx: fld %st(0); fadd %st(0),%st(0); fstpl (BX); ret",
        ),
    ];

    fn fnv(h: &mut u64, w: u32) {
        for b in w.to_le_bytes() {
            *h = (*h ^ b as u64).wrapping_mul(0x100_0000_01b3);
        }
    }

    /// None: AT is taken in this process.
    fn digest(code: &[u8], cfgs: &[Config]) -> Option<u64> {
        let mut jits: Vec<Jit> = cfgs.iter().map(|c| Jit::new(*c)).collect();
        let mut refs: Vec<&mut Jit> = jits.iter_mut().collect();
        let words = jit::codegen_words_at(&mut refs, code, AT)?;
        let mut h = 0xcbf2_9ce4_8422_2325u64;
        for w in words {
            match w {
                Some(w) => {
                    fnv(&mut h, w.len() as u32);
                    w.into_iter().for_each(|x| fnv(&mut h, x));
                }
                None => fnv(&mut h, u32::MAX),
            }
        }
        Some(h)
    }

    /// Processes the pin may take: AT can be taken by the process's own mappings (ASLR; one run
    /// in three on the M2, 26 Nov), and a fresh process has another layout.
    const TRIES: u32 = 4;

    fn rerun(tried: u32) {
        let out = std::process::Command::new(std::env::current_exe().expect("exe"))
            .args([
                "--exact",
                "main_words::switches_off_give_mains_words",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("CALLINL_WORDS_TRY", (tried + 1).to_string())
            .output()
            .expect("run the pin again");
        let so = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success() && so.contains("1 passed"),
            "pin, process {}: {so}{}",
            tried + 1,
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// Each lever set with the unit tier off and on (CALLINL off, as on main: its guard's
    /// shape changed).
    fn configs() -> Vec<Config> {
        let mut v = Vec::new();
        for names in super::LEVERS {
            for unit in [false, true] {
                v.push(Config {
                    unit_cap: if unit { UNIT_CAP_DEFAULT } else { 0 },
                    ..levers(names)
                });
            }
        }
        v
    }

    #[test]
    fn switches_off_give_mains_words() {
        let _g = testkit::lock();
        let probe = testkit::assemble("_p:\nadd %rax,%rbx\nret\n_e:\n")
            .expect("assemble")
            .func("p")
            .to_vec();
        let tried: u32 = std::env::var("CALLINL_WORDS_TRY")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(1);
        let Some(first) = digest(&probe, &[Config::default()]) else {
            assert!(tried < TRIES, "{AT:#x} was taken in {TRIES} processes");
            eprintln!("main_words: {AT:#x} is taken in this process, running again in a new one");
            return rerun(tried);
        };
        let free = "the fixed address is free";
        let mut got = vec![first];
        let cfgs = configs();
        for &(_, body, funcs, _) in CASES {
            got.push(digest(&code(body, funcs, false), &cfgs).expect(free));
        }
        for &(body, funcs) in X87 {
            got.push(digest(&code(body, funcs, false), &cfgs).expect(free));
        }
        if GOLDEN.first() != Some(&got[0]) {
            eprintln!("main_words: another host class (or a capture): {got:#x?}");
            return;
        }
        assert_eq!(GOLDEN, &got[..], "words differ from main's");
    }
}

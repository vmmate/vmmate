//! The CPUID policy (docs/designs/x86-avx.md §6, vmmate_x86::cpuid): a bit is reported only
//! when its instructions run and a named test suite proves it.
//! - Every feature any profile reports names suites, and each exists: `tests/<suite>.rs` (run by
//!   check.sh's x86 gates, `cargo test -p vmmate-x86`) or a `unit:<test fn>` in `src/`.
//! - PF_* and the XSTATE report are derived from the same table (no profile has AVX in CPUID but
//!   not in PF_*/XSTATE, except the CPUID-only `current-noavx` diagnostic).
//! - The CPUID instruction executed by the emulator returns the process profile's table.
//! - CLFLUSHOPT and PREFETCHW (whose suite is this file) execute in the interpreter and the JIT.

use vmmate_x86::Mode;
use vmmate_x86::cpuid::{
    Crypto, FEATURES, PROFILES, Profile, Table, crypto_from, pf, pf_mask, xstate_features,
};
use vmmate_x86::jit::Config;
use vmmate_x86::testkit::{self, Case, Rng};

fn src_has_test(name: &str) -> bool {
    let root = concat!(env!("CARGO_MANIFEST_DIR"), "/src");
    let mut stack = vec![std::path::PathBuf::from(root)];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).unwrap().flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if p.extension().is_some_and(|x| x == "rs")
                && std::fs::read_to_string(&p)
                    .unwrap()
                    .contains(&format!("fn {name}("))
            {
                return true;
            }
        }
    }
    false
}

#[test]
fn every_reported_bit_has_a_suite() {
    let tests = concat!(env!("CARGO_MANIFEST_DIR"), "/tests");
    for (pname, p) in PROFILES {
        for n in p.features() {
            let f = FEATURES.iter().find(|f| f.name == n).unwrap();
            assert!(!f.suites.is_empty(), "{pname}: {n} has no suite");
            for s in f.suites {
                let ok = match s.strip_prefix("unit:") {
                    Some(t) => src_has_test(t),
                    None => std::path::Path::new(&format!("{tests}/{s}.rs")).exists(),
                };
                assert!(ok, "{pname}: feature {n}: suite {s} does not exist");
            }
        }
    }
    // no two rows report the same bit
    for (i, a) in FEATURES.iter().enumerate() {
        for b in &FEATURES[i + 1..] {
            assert!(
                (a.leaf, a.sub, a.reg, a.bit) != (b.leaf, b.sub, b.reg, b.bit),
                "{} and {} share a bit",
                a.name,
                b.name
            );
        }
    }
}

#[test]
fn pf_and_xstate_follow_the_table() {
    for (pname, p) in PROFILES {
        let t = Table::new(*p);
        let feats = p.features();
        let mut want = 0u64;
        for f in FEATURES.iter().filter(|f| feats.contains(&f.name)) {
            if let Some(b) = f.pf {
                want |= 1 << b;
            }
        }
        assert_eq!(pf_mask(&t, false), want, "{pname}");
        assert_eq!(
            pf_mask(&t, true),
            want & !(1 << pf::COMPARE_EXCHANGE128),
            "{pname} i386"
        );
        let avx = feats.contains(&"avx");
        assert_eq!(xstate_features(&t), if avx { 7 } else { 3 }, "{pname}");
        // CPUID's OSXSAVE/AVX bits agree with what the OS view will report
        let l1 = t.query(1, 0, 0)[2];
        assert_eq!(l1 >> 28 & 1 == 1, avx, "{pname}");
        // every profile, VMMATE_X86_AVX=0's included (LOW-3: PF_* follow CPUID there too)
        assert_eq!(t.pf >> pf::AVX & 1 == 1, avx, "{pname} PF_AVX");
        assert_eq!(
            t.pf >> pf::AVX2 & 1 == 1,
            feats.contains(&"avx2"),
            "{pname} PF_AVX2"
        );
    }
}

#[test]
fn cpuid_instruction_returns_the_profile() {
    let _g = testkit::lock();
    let t = vmmate_x86::cpuid::table();
    let code = testkit::assemble("cpuid").expect("assemble").text;
    let mut rng = Rng(0xc1d);
    let data = vec![0u8; 4096];
    for (leaf, sub) in [
        (0u32, 0u32),
        (1, 0),
        (4, 1),
        (7, 0),
        (0xd, 0),
        (0xd, 2),
        (0x8000_0000, 0),
        (0x8000_0001, 0),
    ] {
        for mode in [Mode::Interp, Mode::Jit] {
            let mut snap = testkit::random_snap(&mut rng, data.len() as u64);
            snap.gpr[0] = leaf as u64 | 0xdead_0000_0000_0000;
            snap.gpr[1] = sub as u64;
            let case = Case {
                name: "cpuid",
                code: &code,
                data: &data,
                snap,
                flag_mask: 0,
            };
            let (s, _) = testkit::run_emulated(&case, mode, Config::default()).unwrap();
            let got = [s.gpr[0], s.gpr[3], s.gpr[1], s.gpr[2]];
            let want = t.query(leaf, sub, 0);
            // EBX of leaf 1 and EDX of leaf 0xB carry the executing CPU's ID
            for k in 0..4 {
                if (leaf == 1 && k == 1) || (leaf == 0xb && k == 3) {
                    continue;
                }
                assert_eq!(
                    got[k], want[k] as u64,
                    "{mode:?} leaf {leaf:#x}.{sub} reg {k}"
                );
            }
        }
    }
}

#[test]
fn clflushopt_and_prefetchw_execute() {
    let _g = testkit::lock();
    let code = testkit::assemble(
        "clflushopt (%rsi); prefetchw (%rsi); prefetchw 0x40(%rdi); clflush (%rdi)",
    )
    .expect("assemble")
    .text;
    let mut rng = Rng(0xc1e);
    let data = vec![0x5au8; 4096];
    for mode in [Mode::Interp, Mode::Jit] {
        let snap = testkit::random_snap(&mut rng, data.len() as u64);
        let case = Case {
            name: "hints",
            code: &code,
            data: &data,
            snap,
            flag_mask: 0,
        };
        let (_, out) = testkit::run_emulated(&case, mode, Config::default()).unwrap();
        assert_eq!(out, data, "{mode:?}: hints change no memory");
    }
}

/// `VMMATE_X86_CRYPTO` (x86-emulator.md 10.53): off leaves every profile's table exactly as it
/// is; `aes` adds CPUID.01H:ECX[25] to `current` and nothing else; `1` adds the crypto group
/// (AES, RDRAND with its PF bit, RDSEED, VAES, VPCLMULQDQ) and nothing else, the same bits the
/// `avx2` profile reports; other profiles are unchanged.
#[test]
fn the_crypto_switch_adds_only_the_crypto_bits_to_current() {
    for &(name, p) in PROFILES {
        let t = Table::new(p);
        assert_eq!(t.clone().with_crypto(Crypto::Off), t, "{name}: off");
        for c in [Crypto::Aes, Crypto::All] {
            let on = t.clone().with_crypto(c);
            if p != Profile::Current {
                assert_eq!(on, t, "{name}: {c:?}");
                continue;
            }
            let mut want = t.clone();
            want.l1_ecx |= 1 << 25;
            if c == Crypto::All {
                want.l1_ecx |= 1 << 30;
                want.l7_ebx |= 1 << 18;
                want.l7_ecx |= 1 << 9 | 1 << 10;
                want.pf |= 1 << pf::RDRAND;
                let avx2 = Table::new(Profile::Avx2);
                for (w, a, group) in [
                    (want.l1_ecx, avx2.l1_ecx, 1u32 << 25 | 1 << 30),
                    (want.l7_ebx, avx2.l7_ebx, 1 << 18),
                    (want.l7_ecx, avx2.l7_ecx, 1 << 9 | 1 << 10),
                ] {
                    assert_eq!(w & group, a & group, "{name}: the avx2 profile's bits");
                }
            }
            assert_eq!(
                t.l1_ecx & (1 << 25 | 1 << 30),
                0,
                "current reports crypto bits"
            );
            assert_eq!(on, want, "{name}: {c:?}");
        }
    }
    // on by default (x86-emulator.md 10.55): only an exact "0" turns it off
    assert_eq!(crypto_from(None, true), Crypto::All);
    assert_eq!(crypto_from(Some("0"), true), Crypto::Off);
    assert_eq!(crypto_from(Some("yes"), true), Crypto::All);
    assert_eq!(crypto_from(Some(""), true), Crypto::All);
    for v in ["off", "false", "no", " 0"] {
        assert_eq!(
            crypto_from(Some(v), true),
            Crypto::All,
            "{v:?}: named, still on"
        );
    }
    assert_eq!(crypto_from(Some("aes"), true), Crypto::Aes);
    assert_eq!(crypto_from(Some("1"), true), Crypto::All);
    assert_eq!(crypto_from(None, false), Crypto::Off);
    assert_eq!(crypto_from(Some("1"), false), Crypto::Off);
    assert_eq!(crypto_from(Some("aes"), false), Crypto::Off);
}

/// The switch reaches the guest: a process started with `VMMATE_X86_CRYPTO` set or unset (this
/// test binary, run again for this test alone) reads the group's bits from the CPUID instruction:
/// leaf 1 ECX (AES 25, RDRAND 30) and leaf 7 EBX (RDSEED 18) and ECX (VAES 9, VPCLMULQDQ 10).
#[test]
fn the_crypto_switch_reaches_the_cpuid_instruction() {
    let cpuid = |leaf: u64| {
        let _g = testkit::lock();
        let code = testkit::assemble("cpuid").expect("assemble").text;
        let data = vec![0u8; 4096];
        let mut snap = testkit::random_snap(&mut Rng(0xc7f), data.len() as u64);
        snap.gpr[0] = leaf;
        snap.gpr[1] = 0;
        let case = Case {
            name: "cpuid",
            code: &code,
            data: &data,
            snap,
            flag_mask: 0,
        };
        let (s, _) = testkit::run_emulated(&case, Mode::Jit, Config::default()).unwrap();
        (s.gpr[3] as u32, s.gpr[1] as u32)
    };
    if let Some(v) = std::env::var_os("CPUID_POLICY_CRYPTO_CHILD") {
        let host = vmmate_x86::jit::has_aes() && vmmate_x86::jit::has_pmull();
        let want = match (v.to_str().unwrap(), host) {
            (_, false) | ("0", _) => (0, 0, 0),
            ("aes", true) => (1 << 25, 0, 0),
            _ => (1 << 25 | 1 << 30, 1 << 18, 1 << 9 | 1 << 10),
        };
        let (_, ecx1) = cpuid(1);
        let (ebx7, ecx7) = cpuid(7);
        assert_eq!(
            (
                ecx1 & (1 << 25 | 1 << 30),
                ebx7 & 1 << 18,
                ecx7 & (1 << 9 | 1 << 10)
            ),
            want,
            "VMMATE_X86_CRYPTO={v:?}"
        );
        return;
    }
    // "unset": the default, the whole group
    for v in ["1", "aes", "0", "unset"] {
        let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
        cmd.args([
            "the_crypto_switch_reaches_the_cpuid_instruction",
            "--exact",
            "--test-threads",
            "1",
        ])
        .env("CPUID_POLICY_CRYPTO_CHILD", v)
        .env_remove("VMMATE_X86_CPUID")
        .env_remove("VMMATE_X86_AVX");
        if v == "unset" {
            cmd.env_remove("VMMATE_X86_CRYPTO");
        } else {
            cmd.env("VMMATE_X86_CRYPTO", v);
        }
        let st = cmd.status().expect("run the test binary again");
        assert!(st.success(), "VMMATE_X86_CRYPTO={v}: the child failed");
    }
}

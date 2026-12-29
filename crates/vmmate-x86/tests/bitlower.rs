//! BSF/BSR and register BT/BTS/BTR/BTC lowered without their source copies
//! (a 32/64-bit source read where it is; a copy only when BSF/BSR's destination is its source),
//! BSR's index as CLZ ^ 31/63 (no MOV #31 + SUB), and BT* of a register whose flags no one reads
//! without the AND of the index before LSLV (BT then emits nothing). The words, and the
//! interpreter (the oracle) against the JIT at every width with zero sources, the destination
//! as the source and bit indexes 0, 31, 32 and 63, under Config::default and the engine's levers
//! (crates/vmmate-xtajit engine_config_zero_idiom_and_div_match_the_interpreter has the rows
//! with the Config the engine builds).

use vmmate_x86::Mode;
use vmmate_x86::jit::{self, Config};
use vmmate_x86::testkit::{self, Case, Rng};

/// The engine's default-on switches as levers (tests/zeroidiom.rs ENGINE_ALL).
const ENGINE_ALL: &str = "every,ic,region,unit,callinl,callinl_unit,callinl_x87,fault_flags,\
     split_lock_exact,x87_t1,dispatch2,avxq,statemap,flags2,ywb,shuf1,shuf2,flagx,nzcv_carrier,\
     addr32fold,calllit,ringfault,t2poll,t2retfwd,mmx_lazy,mmxv,mmxwb,rmw_pend,narrow,repchunk,\
     maddkeep,simdlower,blendm,intfast";

fn engine() -> Config {
    let mut c = Config::default().with_levers(ENGINE_ALL).expect("levers");
    c.zero_idiom = true;
    c
}

fn words_of(src: &str, c: Config) -> Vec<u32> {
    let obj = testkit::assemble(&format!("_p:\n{src}\nret\n_e:\n")).expect("assemble");
    let code = obj.func("p");
    let w = testkit::window();
    // SAFETY: the window is mapped read/write for the life of the process; the caller holds
    // testkit::lock.
    let region = unsafe { std::slice::from_raw_parts_mut(w.code as *mut u8, testkit::CODE_REGION) };
    region.fill(0xcc);
    region[..code.len()].copy_from_slice(code);
    jit::block_words(c, w.code).expect("block")
}

/// The host register of a guest register (by name): the MOVZ of a marker immediate into it.
fn host(reg: &str, c: Config) -> u32 {
    let ws = words_of(&format!("mov $0x1d2c,{reg}"), c);
    ws.iter()
        .find(|&&x| x & 0x7f80_0000 == 0x5280_0000 && x >> 5 & 0xffff == 0x1d2c)
        .map(|&x| x & 31)
        .unwrap_or_else(|| panic!("{reg}: no MOVZ #0x1d2c in {ws:08x?}"))
}

/// MOV (ORR from ZR) of either size: (rd, rm, 64-bit).
fn mov(x: u32) -> Option<(u32, u32, bool)> {
    (x & 0x7fe0_ffe0 == 0x2a00_03e0).then_some((x & 31, x >> 16 & 31, x >> 31 == 1))
}

#[test]
fn bit_scans_read_the_source_where_it_is() {
    jit::fault::install_guest_faults();
    let _g = testkit::lock();
    for c in [Config::default(), engine()] {
        let src64 = host("%rbx", c);
        for (op, w, src, dst) in [
            ("bsf", 32, "%ebx", "%ecx"),
            ("bsr", 32, "%ebx", "%ecx"),
            ("bsf", 64, "%rbx", "%rcx"),
            ("bsr", 64, "%rbx", "%rcx"),
        ] {
            let ws = words_of(&format!("{op} {src},{dst}\ncmp %r8,%r9"), c);
            assert!(
                !ws.iter().any(|&x| mov(x).is_some_and(|m| m.1 == src64)),
                "{op}{w}: a copy of the source in {ws:08x?}"
            );
            let clz = ws
                .iter()
                .position(|&x| x & 0x7fff_fc00 == 0x5ac0_1000)
                .unwrap_or_else(|| panic!("{op}{w}: no CLZ in {ws:08x?}"));
            if op == "bsr" {
                assert!(
                    !ws.iter()
                        .any(|&x| x & 0x7fff_ffe0 == 0x5280_03e0 || x & 0x7fff_ffe0 == 0x5280_07e0),
                    "{op}{w}: a MOV #31/#63 in {ws:08x?}"
                );
                let rd = ws[clz] & 31;
                let e = ws[clz + 1];
                assert!(
                    e & 0x7f80_0000 == 0x5200_0000 && e >> 5 & 31 == rd,
                    "{op}{w}: CLZ not followed by its EOR #imm: {ws:08x?}"
                );
            } else {
                assert_eq!(
                    ws[clz - 1] >> 5 & 31,
                    src64,
                    "{op}{w}: RBIT not of the source: {ws:08x?}"
                );
            }
            // the destination as the source: copied (the record reads the source after CSEL)
            let ws = words_of(&format!("{op} {src},{src}\nsetz %r8b"), c);
            assert!(
                ws.iter().any(|&x| mov(x).is_some_and(|m| m.1 == src64)),
                "{op}{w} {src},{src}: no copy of the source in {ws:08x?}"
            );
        }
    }
}

#[test]
fn bit_tests_of_registers_take_fewer_words() {
    jit::fault::install_guest_faults();
    let _g = testkit::lock();
    for c in [Config::default(), engine()] {
        let (eax, ecx) = (host("%rax", c), host("%rcx", c));
        // BT r32 into ADC (a record): no 32-bit copy of the element
        let ws = words_of("bt %ecx,%eax\nadc $0,%edx", c);
        assert!(
            !ws.iter()
                .any(|&x| mov(x).is_some_and(|m| m.1 == eax && !m.2)),
            "bt r32: a copy of the element in {ws:08x?}"
        );
        // BT whose flags no one reads: nothing
        for bt in ["bt %ecx,%eax", "bt %rcx,%rax", "btl $31,%eax", "bt %cx,%ax"] {
            assert_eq!(
                words_of(&format!("{bt}\ncmp %r8,%r9"), c).len(),
                words_of("cmp %r8,%r9", c).len(),
                "{bt} with dead flags emits words"
            );
        }
        // BTS/BTR/BTC r32/r64 with dead flags: no AND of the index, LSLV by its register
        for bts in [
            "bts %ecx,%eax",
            "btr %rcx,%rax",
            "btc %ecx,%eax",
            "bts %rcx,%rcx",
        ] {
            let ws = words_of(&format!("{bts}\ncmp %r8,%r9"), c);
            assert!(
                !ws.iter()
                    .any(|&x| x & 0x7f80_0000 == 0x1200_0000 && x >> 5 & 31 == ecx),
                "{bts}: an AND of the index in {ws:08x?}"
            );
            assert!(
                ws.iter()
                    .any(|&x| x & 0x7fe0_fc00 == 0x1ac0_2000 && x >> 16 & 31 == ecx),
                "{bts}: no LSLV by the index register in {ws:08x?}"
            );
        }
    }
}

fn check(src: &str, flags: u64, seeds: u64, salt: u64) -> Vec<String> {
    let obj = testkit::assemble(&format!("_p:\n{src}\n_e:\n")).expect("assemble");
    let code = obj.func("p");
    let mut failures = Vec::new();
    for seed in 0..seeds {
        let mut rng = Rng(0xb17_5ca0 ^ (salt << 8) ^ seed);
        let data: Vec<u8> = (0..4096).map(|_| rng.u64() as u8).collect();
        let snap = testkit::random_snap(&mut rng, data.len() as u64);
        let case = Case {
            name: src,
            code,
            data: &data,
            snap,
            flag_mask: flags,
        };
        let want = testkit::run_emulated(&case, Mode::Interp, Config::default());
        for (arm, c) in [("default", Config::default()), ("engine", engine())] {
            let got = testkit::run_emulated(&case, Mode::Jit, c);
            let d = match (&want, &got) {
                (Ok(w), Ok(g)) => testkit::diff(w, g, flags),
                (Err(w), Err(g)) if w == g => String::new(),
                (w, g) => format!(
                    "interpreter {:?} JIT {:?}",
                    w.as_ref().err(),
                    g.as_ref().err()
                ),
            };
            if !d.is_empty() {
                failures.push(format!("{src} seed {seed} {arm}:\n{d}"));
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

/// (register names of a width: source, destination)
const REGS: &[(&str, &str, &str)] = &[
    ("%bx", "%cx", "%dx"),
    ("%ebx", "%ecx", "%edx"),
    ("%rbx", "%rcx", "%rdx"),
];

#[test]
fn bit_scans_match_the_interpreter() {
    jit::fault::install_guest_faults();
    let _g = testkit::lock();
    let mut failures = Vec::new();
    let mut n = 0u64;
    for &(s, d, _) in REGS {
        for op in ["bsf", "bsr"] {
            for body in [
                format!("{op} {s},{d}"),
                format!("{op} {d},{d}"),
                format!("{op} {s},{d}\nsetz %r8b\npushf\npop %r13"),
                format!("{op} {d},{d}\njz 1f\nadc $1,%r14\n1:\nsetz %r9b"),
                format!("mov $1,%ebx\n{op} {s},{d}"),
                format!("mov $-1,%rbx\n{op} {s},{d}\nsetnz %r8b"),
                format!("mov $0x80000000,%ebx\n{op} {s},{d}"),
                format!("movabs $0x8000000000000000,%rbx\n{op} {s},{d}"),
            ] {
                failures.extend(check(&body, 0x8d5, 4, n));
                n += 1;
            }
            // a zero source: ZF and the destination (the other flags, undefined, are kept by
            // the JIT from the record before the XOR, whose flags liveness counts as dead,
            // and are a TEST of the source in the interpreter: as on the base, not compared)
            for body in [
                format!("xor %ebx,%ebx\n{op} {s},{d}"),
                format!("xor %ecx,%ecx\n{op} {d},{d}"),
                format!("xor %ebx,%ebx\n{op} {s},{d}\nsetz %r8b\njnz 1f\ninc %r9\n1:"),
                format!("xor %ecx,%ecx\n{op} {d},{d}\nsetz %r8b"),
            ] {
                failures.extend(check(&body, 0x40, 4, n));
                n += 1;
            }
        }
    }
    verdict(failures);
}

#[test]
fn bit_tests_match_the_interpreter() {
    jit::fault::install_guest_faults();
    let _g = testkit::lock();
    let mut failures = Vec::new();
    let mut n = 0x1000u64;
    for &(_, c, a) in REGS {
        for op in ["bt", "bts", "btr", "btc"] {
            let mut bodies = Vec::new();
            for k in [0, 31, 32, 63] {
                let m = format!("mov ${k},%ecx\n");
                bodies.push(format!("{m}{op} {c},{a}\nadc $0,%r8"));
                bodies.push(format!("{m}{op} {c},{a}\nsetz %r8b\nsetc %r9b"));
                bodies.push(format!("{m}{op} {c},{a}\ncmp %r8,%r9"));
                bodies.push(format!("{m}{op} {c},{a}"));
                bodies.push(format!("{m}{op} {c},{c}\nsbb %r8,%r9"));
                bodies.push(format!("{m}{op} {c},{c}\ncmp %r8,%r9"));
            }
            for k in [0, 15, 31, 63] {
                bodies.push(format!("{op} ${k},{a}\nadc $0,%r8"));
                bodies.push(format!("{op} ${k},{a}\ncmp %r8,%r9"));
            }
            bodies.push(format!("{op} {c},{a}\njc 1f\ninc %r8\n1:\nadc $0,%r9"));
            for body in bodies {
                failures.extend(check(&body, 0x8d5, 4, n));
                n += 1;
            }
        }
    }
    verdict(failures);
}

/// r16 BT/BTS/BTR/BTC keep their AND #15 (only 32/64-bit forms shift by the raw index): an index
/// of 17 or 31 names bit 1 or 15, never bit 17 of the register, whose upper bits are set here
/// so that a stray bit 17 shows; with live flags (into ADC, SETC) and dead ones (a CMP after).
#[test]
fn bit_tests_of_r16_mask_the_index() {
    jit::fault::install_guest_faults();
    let _g = testkit::lock();
    let mut failures = Vec::new();
    let mut n = 0x2000u64;
    for op in ["bt", "bts", "btr", "btc"] {
        for k in [17, 31] {
            let pre = format!("movabs $0x5a5a5a5a005a0000,%r10\nor %r10,%rax\nmov ${k},%ecx\n");
            for tail in [
                "adc $0,%r8\nsetc %r9b",
                "cmp %r8,%r9",
                "setc %r9b\npushf\npop %r13",
            ] {
                failures.extend(check(&format!("{pre}{op} %cx,%ax\n{tail}"), 0x8d5, 4, n));
                n += 1;
            }
        }
    }
    verdict(failures);
}

/// BTS/BTR/BTC whose index is their destination, flags dead (32/64 bits: LSLV by the index
/// register itself): the shift reads the index before the write, at indexes 0..63 for the
/// 32-bit form (taken mod 32) as well as the 64-bit one.
#[test]
fn bit_tests_indexed_by_their_destination() {
    jit::fault::install_guest_faults();
    let _g = testkit::lock();
    let mut failures = Vec::new();
    let mut n = 0x3000u64;
    for body in [
        "bts %rax,%rax",
        "btr %eax,%eax",
        "btc %eax,%eax",
        "btr %rax,%rax",
    ] {
        for k in [0u64, 5, 31, 32, 33, 63, 0x1234_5678, 0x7fff_ffe1] {
            let pre = format!("movabs $0xa5a5a5a500000000,%rax\nor ${k},%rax\n");
            for tail in ["cmp %r8,%r9", "adc $0,%r8"] {
                failures.extend(check(&format!("{pre}{body}\n{tail}"), 0x8d5, 2, n));
                n += 1;
            }
        }
    }
    verdict(failures);
}

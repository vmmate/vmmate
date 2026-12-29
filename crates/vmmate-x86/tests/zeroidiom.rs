//! ZEROIDIOM (`Config::zero_idiom`; AArch64 has no EOR-self zero idiom, so
//! DIV after XOR EDX,EDX waited on the last remainder): XOR/SUB of a register with itself at
//! every width, and legacy SSE PXOR/XORPS/XORPD/PANDN/PSUB*/PCMPGT* of a register with itself,
//! zero the destination without reading it (8/16-bit and AH..BH: only their bits, the others
//! merged). The words (no EOR/SUB of a register with itself, no MOV or BFI into it, MOVI #0 for
//! the vectors) and the interpreter (the oracle) against the JIT with the switch on and off under
//! the engine's levers, flags included. x64 and i386 words; x64 runs (with the Config the engine
//! builds: crates/vmmate-xtajit `engine_config_zero_idiom_and_div_match_the_interpreter`).

use vmmate_x86::Mode;
use vmmate_x86::jit::{self, Config};
use vmmate_x86::testkit::{self, Case, Rng};

/// The engine's default-on switches as levers (xtajit config_from_env), NARROW too.
const ENGINE_ALL: &str = "every,ic,region,unit,callinl,callinl_unit,callinl_x87,fault_flags,\
     split_lock_exact,x87_t1,dispatch2,avxq,statemap,flags2,ywb,shuf1,shuf2,flagx,nzcv_carrier,\
     addr32fold,calllit,ringfault,t2poll,t2retfwd,mmx_lazy,mmxv,mmxwb,rmw_pend,narrow,repchunk,\
     maddkeep,simdlower,blendm,intfast";

fn cfg(levers: &str, on: bool) -> Config {
    let mut c = Config::default()
        .with_levers(levers)
        .unwrap_or_else(|| panic!("unknown lever in {levers}"));
    c.zero_idiom = on;
    c
}

/// (AT&T source, the scalar width, i386 too)
const SCALAR: &[(&str, u8, bool)] = &[
    ("xor %al,%al", 1, true),
    ("sub %al,%al", 1, true),
    ("xor %ah,%ah", 1, true),
    ("sub %bh,%bh", 1, true),
    ("xor %sil,%sil", 1, false),
    ("sub %r9b,%r9b", 1, false),
    ("xor %ax,%ax", 2, true),
    ("sub %dx,%dx", 2, true),
    ("xor %r10w,%r10w", 2, false),
    ("xor %edx,%edx", 4, true),
    ("sub %ecx,%ecx", 4, true),
    ("xor %r11d,%r11d", 4, false),
    ("xor %rdx,%rdx", 8, false),
    ("sub %r12,%r12", 8, false),
];

const VECTOR: &[&str] = &[
    "pxor %xmm1,%xmm1",
    "xorps %xmm2,%xmm2",
    "xorpd %xmm3,%xmm3",
    "pandn %xmm4,%xmm4",
    "psubb %xmm5,%xmm5",
    "psubw %xmm6,%xmm6",
    "psubd %xmm7,%xmm7",
    "psubq %xmm8,%xmm8",
    "psubsb %xmm9,%xmm9",
    "psubusw %xmm10,%xmm10",
    "pcmpgtb %xmm11,%xmm11",
    "pcmpgtd %xmm12,%xmm12",
];

/// `src` assembled at the test window's code address (returned).
fn placed(src: &str, c: Config) -> u64 {
    let pre = if c.bits32 { ".code32\n" } else { "" };
    let obj = testkit::assemble(&format!("{pre}_p:\n{src}\nret\n_e:\n")).expect("assemble");
    let code = obj.func("p");
    let w = testkit::window();
    // SAFETY: the window is mapped read/write for the life of the process; the caller holds
    // testkit::lock.
    let region = unsafe { std::slice::from_raw_parts_mut(w.code as *mut u8, testkit::CODE_REGION) };
    region.fill(0xcc);
    region[..code.len()].copy_from_slice(code);
    w.code
}

fn words_of(src: &str, c: Config) -> Vec<u32> {
    jit::block_words(c, placed(src, c)).expect("block")
}

/// [`words_of`] with the host values the block embeds (a helper instruction's heap address
/// among them) masked: the same code's words wherever those were allocated (a whole-crate run
/// moved one by 0x20).
fn words_pi(src: &str, c: Config) -> Vec<u32> {
    jit::block_words_pi(c, placed(src, c)).expect("block")
}

/// EOR/SUB (shifted register, either size) of a register with itself: (rd, rn).
fn self_op(x: u32) -> Option<(u32, u32)> {
    let (rd, rn, rm) = (x & 31, x >> 5 & 31, x >> 16 & 31);
    let hit = x & 0x7f20_fc00 == 0x4a00_0000 || x & 0x7f20_fc00 == 0x4b00_0000;
    (hit && rn == rm).then_some((rd, rn))
}

/// With the switch: the zeroing word (MOVZ #0, or with dead flags an AND of the low bits with
/// rd = rn), nothing before it reads the register, and with the flags dead (a CMP after it) no EOR/SUB of a
/// register with itself and no MOV or BFI into it after (with live flags the record's
/// computation from the zeroed register may write it back); the switch changes the 8/16-bit
/// forms' words.
#[test]
fn scalar_self_zeroing_reads_nothing() {
    jit::fault::install_guest_faults();
    let _g = testkit::lock();
    for &(src, size, i386) in SCALAR {
        for bits32 in [false, true] {
            if bits32 && !i386 {
                continue;
            }
            for (levers, live) in [("", false), (ENGINE_ALL, false), (ENGINE_ALL, true)] {
                if live && size < 4 {
                    // (the merge reads the old register: the record's path as before)
                    continue;
                }
                let body = if live {
                    format!("{src}\nsetz %cl\nsetp %ch")
                } else {
                    format!("{src}\ncmp %ebp,%edi")
                };
                let c = Config {
                    bits32,
                    ..cfg(levers, true)
                };
                let ws = words_of(&body, c);
                let zero = ws.iter().position(|&x| {
                    if size >= 4 {
                        x & 0x7fff_ffe0 == 0x5280_0000
                    } else {
                        x & 0xff80_0000 == 0x9200_0000 && x & 31 == x >> 5 & 31
                    }
                });
                let z = zero.unwrap_or_else(|| {
                    panic!("{src} bits32 {bits32} {levers:?}: no zeroing word in {ws:08x?}")
                });
                let rd = ws[z] & 31;
                for &x in &ws[..z] {
                    assert!(
                        self_op(x).is_none_or(|r| r.1 != rd),
                        "{src} bits32 {bits32}: {x:08x} reads x{rd} before it is zeroed"
                    );
                }
                if live {
                    continue;
                }
                for &x in &ws[z + 1..] {
                    assert!(
                        self_op(x).is_none(),
                        "{src} bits32 {bits32} {levers:?}: {x:08x} of a register with itself"
                    );
                    let mov = x & 0x7fe0_ffe0 == 0x2a00_03e0;
                    let bfm = x & 0x7f80_0000 == 0x3300_0000;
                    assert!(
                        !((mov || bfm) && x & 31 == rd),
                        "{src} bits32 {bits32} {levers:?}: {x:08x} writes x{rd} again"
                    );
                }
            }
        }
        if size < 4 {
            let body = format!("{src}\ncmp %ebp,%edi");
            assert_ne!(
                words_of(&body, cfg(ENGINE_ALL, false)),
                words_of(&body, cfg(ENGINE_ALL, true)),
                "{src}: the switch changes the words"
            );
        }
    }
}

/// The vector forms: one MOVI #0 and no three-register vector op of a register with itself;
/// without the switch, the three-register form as before.
#[test]
fn vector_self_zeroing_is_a_movi() {
    jit::fault::install_guest_faults();
    let _g = testkit::lock();
    let three_same = |x: u32| x & 0x9f20_0400 == 0x0e20_0400 && x >> 5 & 31 == x >> 16 & 31;
    for &src in VECTOR {
        for levers in ["", ENGINE_ALL] {
            let ws = words_of(src, cfg(levers, true));
            assert!(
                ws.iter().any(|&x| x & 0xffff_ffe0 == 0x6f00_e400),
                "{src} {levers:?}: no MOVI #0 in {ws:08x?}"
            );
            assert!(
                !ws.iter().any(|&x| three_same(x)),
                "{src} {levers:?}: a vector op of a register with itself in {ws:08x?}"
            );
        }
        let ws = words_of(src, cfg(ENGINE_ALL, false));
        assert!(
            ws.iter().any(|&x| three_same(x)),
            "{src}: without the switch, the vector op as before"
        );
    }
}

fn check(src: &str, name: &str, flags: u64, seeds: u64, salt: u64) -> Vec<String> {
    let obj = testkit::assemble(&format!("_p:\n{src}\n_e:\n")).expect("assemble");
    let code = obj.func("p");
    let mut failures = Vec::new();
    for seed in 0..seeds {
        let mut rng = Rng(0x2e40_1d10 ^ (salt << 8) ^ seed);
        let data: Vec<u8> = (0..4096).map(|_| rng.u64() as u8).collect();
        let snap = testkit::random_snap(&mut rng, data.len() as u64);
        let case = Case {
            name,
            code,
            data: &data,
            snap,
            flag_mask: flags,
        };
        let want = testkit::run_emulated(&case, Mode::Interp, Config::default());
        for lv in ["", "statemap,flags2,flagx,nzcv_carrier", ENGINE_ALL] {
            for on in [false, true] {
                let got = testkit::run_emulated(&case, Mode::Jit, cfg(lv, on));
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

/// Every scalar form after a flag producer (each lazy kind's state before it), ending with it
/// (ZF, PF, AF, SF, OF and CF compared), read by SETcc/ADC/SBB before a second one, and with the
/// flags dead before a DIV; the merged upper bits are in the registers compared.
#[test]
fn scalar_self_zeroing_matches_the_interpreter() {
    jit::fault::install_guest_faults();
    let _g = testkit::lock();
    let mut failures = Vec::new();
    for (n, &(src, size, _)) in SCALAR.iter().enumerate() {
        for (k, pre) in [
            "cmp %r8,%r9",
            "add %r10d,%r11d",
            "incb %r13b",
            "shl $3,%r14",
        ]
        .iter()
        .enumerate()
        {
            failures.extend(check(
                &format!("{pre}\n{src}"),
                src,
                0x8d5,
                4,
                (n * 8 + k) as u64,
            ));
        }
        failures.extend(check(
            &format!(
                "cmp %r8,%r9\n{src}\nsetz %r13b\nsetp %r14b\nadc $7,%r15\nsbb %r13,%r14\n{src}"
            ),
            src,
            0x8d5,
            6,
            0x100 + n as u64,
        ));
        if size == 4 {
            failures.extend(check(
                &format!("{src}\nor $1,%ebx\ndivl %ebx"),
                src,
                0,
                6,
                0x200 + n as u64,
            ));
        }
    }
    verdict(failures);
}

/// Every vector form between two vector ops (legacy SSE: the upper halves as they were), and VEX
/// zero idioms around a legacy one (VEX.128: the upper half zeroed).
#[test]
fn vector_self_zeroing_matches_the_interpreter() {
    jit::fault::install_guest_faults();
    let _g = testkit::lock();
    let mut failures = Vec::new();
    for (n, &src) in VECTOR.iter().enumerate() {
        failures.extend(check(
            &format!("paddd %xmm13,%xmm14\n{src}\npaddb %xmm0,%xmm15"),
            src,
            0,
            4,
            0x300 + n as u64,
        ));
    }
    failures.extend(check(
        "vpxor %xmm2,%xmm2,%xmm2\nvxorps %ymm3,%ymm3,%ymm3\npxor %xmm4,%xmm4\nvpsubq %xmm5,%xmm5,%xmm5",
        "vex",
        0,
        6,
        0x380,
    ));
    verdict(failures);
}

/// SUB of a register with itself whose flags are live: XOR's words exactly (a LOGIC record of
/// the zeroed register, no operand saved), and with 32/64 bits nothing that reads the register
/// before its MOVZ, no EOR/SUB of it with itself, and under the engine's levers fewer words than
/// the SUB record (FLAGS2 saved the operand into FS1), x64 and i386, under the engine's levers
/// and Config::default with the switch.
#[test]
fn sub_self_with_live_flags_is_xors_record() {
    jit::fault::install_guest_faults();
    let _g = testkit::lock();
    for &(src, size, i386) in SCALAR {
        let Some(ops) = src.strip_prefix("sub ") else {
            continue;
        };
        for bits32 in [false, true] {
            if bits32 && !i386 {
                continue;
            }
            for levers in ["", "statemap,flags2,flagx,nzcv_carrier", ENGINE_ALL] {
                for tail in ["setz %cl\nsetp %ch", "pushf\npop %ebx"] {
                    let tail = if bits32 {
                        tail.to_string()
                    } else {
                        tail.replace("%ebx", "%rbx")
                    };
                    let c = Config {
                        bits32,
                        ..cfg(levers, true)
                    };
                    let ws = words_of(&format!("{src}\n{tail}"), c);
                    assert_eq!(
                        words_pi(&format!("{src}\n{tail}"), c),
                        words_pi(&format!("xor {ops}\n{tail}"), c),
                        "{src} bits32 {bits32} {levers:?} {tail:?}: not XOR's words"
                    );
                    if size < 4 {
                        continue;
                    }
                    let z = ws
                        .iter()
                        .position(|&x| x & 0x7fff_ffe0 == 0x5280_0000)
                        .unwrap_or_else(|| panic!("{src}: no MOVZ #0 in {ws:08x?}"));
                    let rd = ws[z] & 31;
                    for (k, &x) in ws.iter().enumerate() {
                        let mov = x & 0x7fe0_ffe0 == 0x2a00_03e0;
                        assert!(
                            !(k < z && mov && x >> 16 & 31 == rd),
                            "{src} bits32 {bits32} {levers:?}: {x:08x} reads x{rd} before the MOVZ"
                        );
                        assert!(
                            self_op(x).is_none_or(|r| r.1 != rd),
                            "{src} bits32 {bits32} {levers:?}: {x:08x} of x{rd} with itself"
                        );
                    }
                    if levers == ENGINE_ALL {
                        let off = Config {
                            zero_idiom: false,
                            ..c
                        };
                        let before = words_of(&format!("{src}\n{tail}"), off);
                        assert!(
                            ws.len() < before.len(),
                            "{src} bits32 {bits32} {tail:?}: {} words, {} as a SUB record",
                            ws.len(),
                            before.len()
                        );
                    }
                }
            }
        }
    }
}

/// SUB of a register with itself, every width, its flags read (ZF, PF, AF, SF, OF and CF all
/// compared): as the last writer, through PUSHF, SETcc, Jcc, CMOVcc and ADC/SBB, after each lazy
/// kind's producer.
#[test]
fn sub_self_with_live_flags_matches_the_interpreter() {
    jit::fault::install_guest_faults();
    let _g = testkit::lock();
    let mut failures = Vec::new();
    for (n, &(src, _, _)) in SCALAR.iter().enumerate() {
        if !src.starts_with("sub ") {
            continue;
        }
        for (k, body) in [
            format!("cmp %r8,%r9\n{src}"),
            format!("add %r10,%r11\n{src}\npushf\npop %r13"),
            format!("shl $3,%r14\n{src}\nsetz %r13b\nsetnp %r14b\nseta %r15b\nsetl %bpl"),
            format!("incb %r13b\n{src}\njnz 1f\nadc $7,%r15\n1:\nsbb %r13,%r14"),
            format!("{src}\ncmovnz %r8,%r9\ncmovs %r10,%r11\njbe 1f\nnop\n1:\nadc %r13,%r14"),
        ]
        .iter()
        .enumerate()
        {
            failures.extend(check(body, src, 0x8d5, 4, 0x400 + (n * 8 + k) as u64));
        }
    }
    verdict(failures);
}

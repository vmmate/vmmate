//! TIER3 WP-C (YWB, \`Config::ywb\`): YMM upper halves kept unstored in the pool registers
//! v24..v31 across instructions that can fault (translate/avx.rs). Runs agree with the
//! interpreter (upper halves compared directly and through memory), the construction rule never
//! needs a retry on these bodies, and with YWB off the translation is the same as before.
//! Its own test binary: the guest fault handler is process-wide.

use std::sync::atomic::Ordering;
use vmmate_x86::jit::{AVXQ_ALL, Config, STATEMAP_APPLIED, Tso, YWB_KEPT, YWB_RETRIES, fault};
use vmmate_x86::state::{fl, reg};
use vmmate_x86::testkit::{self, Rng};
use vmmate_x86::{CpuState, Emulator, Exit, Fault, Mode};

fn ywb(base: Config) -> Config {
    Config {
        ywb: true,
        statemap: true,
        ..base
    }
}

fn modes() -> Vec<(&'static str, Mode, Config)> {
    vec![
        ("interp", Mode::Interp, Config::default()),
        ("jit-ywb", Mode::Jit, ywb(Config::default())),
        (
            "jit-ywb-avxq",
            Mode::Jit,
            ywb(Config {
                avxq: AVXQ_ALL,
                ..Config::default()
            }),
        ),
        (
            "jit-ywb-every",
            Mode::Jit,
            ywb(Config {
                avxq: AVXQ_ALL,
                tso: Tso::Rcpc,
                ..Config::default().with_levers("every").expect("levers")
            }),
        ),
        (
            "jit-ywb-region",
            Mode::Jit,
            ywb(Config {
                avxq: AVXQ_ALL,
                ..Config::default()
                    .with_levers("every,region")
                    .expect("levers")
            }),
        ),
        (
            "jit-ywb-vra",
            Mode::Jit,
            ywb(Config {
                vra: true,
                avxq: AVXQ_ALL,
                maddubs_keep: true,
                shuf_single: true,
                ..Config::default().with_levers("every").expect("levers")
            }),
        ),
        (
            "jit-ywb-vra-region",
            Mode::Jit,
            ywb(Config {
                vra: true,
                avxq: AVXQ_ALL,
                maddubs_keep: true,
                shuf_single: true,
                ..Config::default()
                    .with_levers("every,region")
                    .expect("levers")
            }),
        ),
    ]
}

/// Special singles and doubles and random bits, per 8-byte slot.
fn special(rng: &mut Rng) -> u64 {
    const S32: &[u32] = &[
        0x7fc0_0000,
        0x7fa0_0001,
        0x7f80_0000,
        0,
        0x8000_0000,
        0x3f80_0000,
    ];
    match rng.below(5) {
        0 => rng.u64(),
        1 | 2 => {
            (0x3f80_0000 + rng.below(0x0100_0000)) | (0x3f80_0000 + rng.below(0x0100_0000)) << 32
        }
        3 => 0x3ff0_0000_0000_0000 + rng.below(1 << 52),
        _ => *rng.pick(S32) as u64 | (*rng.pick(S32) as u64) << 32,
    }
}

fn start(rng: &mut Rng, data: &mut Vec<u8>) -> CpuState {
    data.clear();
    while data.len() < 4096 {
        let v = special(rng);
        data.extend_from_slice(&v.to_le_bytes());
    }
    let snap = testkit::random_snap(rng, data.len() as u64);
    let mut c = snap.to_cpu(0);
    for k in 0..16 {
        c.xmm[k] = [special(rng), special(rng)];
        c.ymmh[k] = [special(rng), special(rng)];
    }
    c
}

fn code_of(body: &str) -> testkit::Object {
    testkit::assemble(&format!(
        ".globl _t\n_t:\n{}\n.globl _end\n_end:\n",
        body.replace("; ", "\n")
    ))
    .unwrap_or_else(|e| panic!("{body}: {e}"))
}

fn run(
    code: &[u8],
    stop: usize,
    data: &[u8],
    c: &mut CpuState,
    mode: Mode,
    cfg: Config,
) -> (Exit, Vec<u8>) {
    let w = testkit::window();
    // SAFETY: the window is ours while we hold testkit::lock (the callers do).
    unsafe {
        std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_LIMIT);
        std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
        std::ptr::copy_nonoverlapping(data.as_ptr(), w.data as *mut u8, data.len());
    }
    let mut emu = Emulator::with_config(mode, cfg);
    emu.add_exit(w.code + stop as u64);
    c.rip = w.code;
    // SAFETY: the code touches the window's data region only (or the pages a test maps).
    let exit = unsafe { emu.run(c) };
    let mut out = vec![0u8; data.len()];
    // SAFETY: as above.
    unsafe { std::ptr::copy_nonoverlapping(w.data as *const u8, out.as_mut_ptr(), data.len()) };
    (exit, out)
}

fn state_diff(a: &CpuState, b: &CpuState) -> String {
    let mut d = String::new();
    for k in 0..16 {
        if a.gpr[k] != b.gpr[k] {
            d += &format!("r{k} {:#x} vs {:#x}\n", a.gpr[k], b.gpr[k]);
        }
        if a.xmm[k] != b.xmm[k] {
            d += &format!("xmm{k} {:x?} vs {:x?}\n", a.xmm[k], b.xmm[k]);
        }
        if a.ymmh[k] != b.ymmh[k] {
            d += &format!("ymmh{k} {:x?} vs {:x?}\n", a.ymmh[k], b.ymmh[k]);
        }
    }
    if (a.rflags() ^ b.rflags()) & fl::ARITH != 0 {
        d += &format!("rflags {:#x} vs {:#x}\n", a.rflags(), b.rflags());
    }
    if a.mxcsr & !2 != b.mxcsr & !2 {
        d += &format!("mxcsr {:#x} vs {:#x}\n", a.mxcsr, b.mxcsr);
    }
    if a.rip != b.rip {
        d += &format!("rip {:#x} vs {:#x}\n", a.rip, b.rip);
    }
    d
}

/// Every mode against the interpreter on \`body\`, \`seeds\` random starts; the failures.
fn compare(body: &str, seeds: u64) -> Vec<String> {
    let obj = code_of(body);
    let code = &obj.text[obj.sym("t")..obj.sym("end")];
    let mut failures = Vec::new();
    for seed in 0..seeds {
        let mut rng = Rng(0x0079_7762 ^ seed.wrapping_mul(0x9e37_79b9));
        let mut data = Vec::new();
        let c0 = start(&mut rng, &mut data);
        let mut want = c0.clone();
        let (exit, wm) = run(
            code,
            code.len(),
            &data,
            &mut want,
            Mode::Interp,
            Config::default(),
        );
        assert!(
            matches!(exit, Exit::Boundary(_)),
            "{body} [interp]: {exit:?}"
        );
        for (name, mode, cfg) in modes().into_iter().skip(1) {
            let mut c = c0.clone();
            let (exit, mem) = run(code, code.len(), &data, &mut c, mode, cfg);
            assert!(
                matches!(exit, Exit::Boundary(_)),
                "{body} [{name}]: {exit:?}"
            );
            let mut d = state_diff(&want, &c);
            if wm != mem {
                d += "memory differs\n";
            }
            if !d.is_empty() {
                failures.push(format!("{body}\n  seed {seed} [{name}]:\n{d}"));
            }
        }
    }
    failures
}

/// Every prefix of a mixed float/FMA/zeroing/integer body (VEX and legacy SSE, register and
/// memory forms) agrees with the interpreter: a wrong record shows at the first prefix it breaks.
#[test]
fn body_prefixes_match_the_interpreter() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let body = "vaddps %ymm1,%ymm2,%ymm3; add %rcx,%rax; vmovaps %ymm3,%ymm4; vfmadd231ps %ymm1,%ymm2,%ymm3; vfnmadd231pd %ymm5,%ymm6,%ymm4; vxorps %ymm7,%ymm7,%ymm7; vaddps %ymm7,%ymm4,%ymm8; vpsubq %ymm9,%ymm9,%ymm9; vpaddq %ymm9,%ymm8,%ymm10; vfmadd231pd 0x200(%rsi),%ymm10,%ymm11; vmulpd %ymm11,%ymm3,%ymm12; vdivpd %ymm12,%ymm4,%ymm13; vsubps 0x220(%rsi),%ymm13,%ymm14; vpermpd $0xd8,0x220(%rsi),%ymm15; psignb %xmm1,%xmm2; psignd 0x200(%rsi),%xmm3; psignw %xmm4,%xmm4";
    let pro: Vec<String> = (0..16)
        .map(|k| format!("vmovdqu {}(%rsi),%ymm{k}", 32 * k))
        .collect();
    let pro = pro.join("; ");
    let parts: Vec<&str> = body.split("; ").collect();
    for n in 1..=parts.len() {
        let epi: Vec<String> = (0..16)
            .map(|k| format!("vmovdqu %ymm{k},{}(%rdi)", 0x200 + 32 * k))
            .collect();
        let f = compare(
            &format!(
                "{pro}; {}; {}; vzeroupper",
                parts[..n].join("; "),
                epi.join("; ")
            ),
            8,
        );
        if !f.is_empty() {
            panic!("first failing prefix {n}:\n{}", f[0]);
        }
    }
}
const AS32: &[u32] = &[
    0x7fc0_0000,
    0xffc0_0000,
    0x7fa0_0001,
    0xff80_0101,
    0x7f80_0000,
    0xff80_0000,
    0,
    0x8000_0000,
    0x0000_0001,
    0x8040_0000,
    0x0080_0000,
    0x3f80_0000,
    0xbf80_0000,
    0x7f7f_ffff,
    0x4f00_0000,
    0xcf00_0000,
    0x3f00_0000,
    0x4040_0000,
    0x4b80_0000,
    0x3380_0000,
    0x477f_e000,
    0x4780_0000,
    0x387f_c000,
    0x3300_0000,
];
const AS64: &[u64] = &[
    0x7ff8_0000_0000_0000,
    0xfff8_0000_0000_0000,
    0x7ff4_0000_0000_0001,
    0xfff0_0000_0000_0010,
    0x7ff0_0000_0000_0000,
    0xfff0_0000_0000_0000,
    0,
    0x8000_0000_0000_0000,
    1,
    0x8008_0000_0000_0000,
    0x3ff0_0000_0000_0000,
    0xbff0_0000_0000_0000,
    0x41e0_0000_0000_0000,
    0xc1e0_0000_0020_0000,
    0x3fe0_0000_0000_0000,
    0x4330_0000_0000_0001,
    0x7fef_ffff_ffff_ffff,
];

/// 4096 bytes: per 8-byte slot, random bytes, two special singles or a special double.
fn ainput(rng: &mut Rng) -> Vec<u8> {
    let mut d = Vec::with_capacity(4096);
    while d.len() < 4096 {
        let v = match rng.below(5) {
            0 | 1 => rng.u64(),
            2 | 3 => *rng.pick(AS32) as u64 | (*rng.pick(AS32) as u64) << 32,
            _ => *rng.pick(AS64),
        };
        d.extend_from_slice(&v.to_le_bytes());
    }
    d
}

/// The same body on NaN, infinity, denormal and boundary inputs (tests/avx.rs's special values):
/// every JIT mode writes the interpreter's bytes.
#[test]
fn special_inputs_match_the_interpreter() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let body = "vaddps %ymm1,%ymm2,%ymm3; add %rcx,%rax; vmovaps %ymm3,%ymm4; vfmadd231ps %ymm1,%ymm2,%ymm3; vfnmadd231pd %ymm5,%ymm6,%ymm4; vxorps %ymm7,%ymm7,%ymm7; vaddps %ymm7,%ymm4,%ymm8; vpsubq %ymm9,%ymm9,%ymm9; vpaddq %ymm9,%ymm8,%ymm10; vfmadd231pd 0x200(%rsi),%ymm10,%ymm11; vmulpd %ymm11,%ymm3,%ymm12; vdivpd %ymm12,%ymm4,%ymm13; vsubps 0x220(%rsi),%ymm13,%ymm14; vpermpd $0xd8,0x220(%rsi),%ymm15; psignb %xmm1,%xmm2; psignd 0x200(%rsi),%xmm3; psignw %xmm4,%xmm4";
    let pro: Vec<String> = (0..16)
        .map(|k| format!("vmovdqu {}(%rsi),%ymm{k}", 32 * k))
        .collect();
    let mut epi: Vec<String> = (0..16)
        .map(|k| format!("vmovdqu %ymm{k},{}(%rdi)", 0x200 + 32 * k))
        .collect();
    epi.push("vzeroupper".into());
    let src = format!(
        ".globl _c\n_c:\n{}\n.globl _zz_end\n_zz_end:\n",
        format!("{}; {body}; {}", pro.join("; "), epi.join("; ")).replace("; ", "\n")
    );
    let obj = testkit::assemble(&src).expect("asm");
    let code = obj.func("c");
    let mut bad = Vec::new();
    for seed in 1..=8u64 {
        let mut rng = Rng(seed * 0x9e37_79b9 + code.len() as u64);
        let data = ainput(&mut rng);
        let snap = testkit::random_snap(&mut rng, data.len() as u64);
        let case = testkit::Case {
            name: "c",
            code,
            data: &data,
            snap,
            flag_mask: fl::ARITH,
        };
        let want = testkit::run_emulated(&case, Mode::Interp, Config::default()).expect("interp");
        for (name, mode, cfg) in modes().into_iter().skip(1) {
            let got = testkit::run_emulated(&case, mode, cfg).expect("jit");
            if got.1 != want.1 {
                let k = (0..want.1.len()).find(|&k| want.1[k] != got.1[k]).unwrap();
                bad.push(format!(
                    "seed {seed} [{name}] data[{k:#x}] {:#x} vs {:#x}",
                    want.1[k], got.1[k]
                ));
            }
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

/// A region (loop with side paths) whose paths keep dirty halves across an x87 tail that
/// canonicalises mid-path (translate/x87.rs x87_tails) and a copy into a fresh register.
#[test]
fn region_with_x87_tail_matches_the_interpreter() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let body = "mov $9,%ecx; 1: test $4,%cl; jnz 4f; test $1,%cl; jnz 3f; vpaddw %ymm1,%ymm2,%ymm3; 2: dec %ecx; jnz 1b; jmp 9f; 3: vpmaddubsw %ymm4,%ymm5,%ymm6; vmovdqa %ymm6,%ymm9; fld1; fstp %st(0); vpaddw %ymm9,%ymm6,%ymm7; jmp 2b; 4: vpsubw %ymm7,%ymm6,%ymm3; jmp 2b; 9:";
    let f = compare(body, 3);
    assert!(f.is_empty(), "{}", f.join("\n"));
}

/// Producers of unstored upper halves (float, FMA, copy, zeroing, integer, permute).
const PRODUCERS: &[&str] = &[
    "vaddps %ymm1,%ymm2,%ymm3; vmulpd %ymm3,%ymm4,%ymm5",
    "vfmadd231pd %ymm4,%ymm5,%ymm6; vmovaps %ymm6,%ymm3",
    "vxorps %ymm7,%ymm7,%ymm7; vaddps %ymm7,%ymm1,%ymm3",
    "vpaddq %ymm1,%ymm2,%ymm3; vpermpd $0xd8,%ymm3,%ymm6",
    "vsubps %ymm2,%ymm1,%ymm3; vmovaps %xmm4,%xmm6",
];

/// Instructions that fault at the unmapped address in RDX/EDX, with the halves above dirty:
/// integer, VEX loads into a dirty register, read-modify forms, stores, legacy SSE.
const FAULTING: &[&str] = &[
    "mov (%rdx), %ecx",
    "vmovdqu (%rdx), %ymm3",
    "vaddps (%rdx), %ymm3, %ymm3",
    "vfmadd231ps (%rdx), %ymm6, %ymm6",
    "vmovdqu %ymm3, (%rdx)",
    "movdqu (%rdx), %xmm3",
    "vpaddq (%rdx), %ymm6, %ymm5",
    "add %ecx, (%rdx)",
];

fn fault_diff(n: usize, ei: Exit, ci: &CpuState, e: Exit, c: &CpuState) -> String {
    let mut d = String::new();
    if e != ei {
        d += &format!("exit {e:?} vs {ei:?}\n");
    }
    if c.rip != ci.rip {
        d += &format!("rip {:#x} vs {:#x}\n", c.rip, ci.rip);
    }
    for k in 0..n {
        if c.gpr[k] != ci.gpr[k] {
            d += &format!("r{k} {:#x} vs {:#x}\n", c.gpr[k], ci.gpr[k]);
        }
        if c.xmm[k] != ci.xmm[k] {
            d += &format!("xmm{k} {:x?} vs {:x?}\n", c.xmm[k], ci.xmm[k]);
        }
        if c.ymmh[k] != ci.ymmh[k] {
            d += &format!("ymmh{k} {:x?} vs {:x?}\n", c.ymmh[k], ci.ymmh[k]);
        }
    }
    d
}

/// The YWB configurations a fault is checked under (the halves are kept with AVXQ's deferral).
fn fault_configs() -> Vec<(&'static str, Config)> {
    modes()
        .into_iter()
        .skip(2)
        .map(|(n, _, c)| (n, c))
        .collect()
}

/// x86-64: a guest page fault with upper halves unstored in the pool ends in the interpreter
/// helper's state (every YMM upper half from the record), the fault path applies records, the
/// halves were really kept, and no translation went again without YWB.
#[test]
fn faults_with_unstored_halves_report_the_interpreters_state() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let w = testkit::window();
    let applied = || STATEMAP_APPLIED[0].load(Ordering::Relaxed);
    let (a0, k0, r0) = (
        applied(),
        YWB_KEPT.load(Ordering::Relaxed),
        YWB_RETRIES.load(Ordering::Relaxed),
    );
    let mut failures = Vec::new();
    for (pi, p) in PRODUCERS.iter().enumerate() {
        for f in FAULTING {
            let body = format!("{p}; {f}; nop");
            let obj = code_of(&body);
            let code = &obj.text[obj.sym("t")..obj.sym("end")];
            for seed in 0..2u64 {
                let mut rng = Rng(0x7977_6266 ^ (pi as u64) << 8 ^ seed);
                let mut data = Vec::new();
                let mut s = start(&mut rng, &mut data);
                s.gpr[reg::RSP] = w.data + 0x8000;
                s.gpr[reg::RDX] = 0x10;
                let helper = Config {
                    interp_only: true,
                    ..Config::default()
                };
                let mut ci = s.clone();
                let (ei, _) = run(code, code.len(), &data, &mut ci, Mode::Jit, helper);
                assert_eq!(ei, Exit::Fault(Fault::PageFault), "{body}: interpreter");
                for (name, cfg) in fault_configs() {
                    let mut c = s.clone();
                    let (e, _) = run(code, code.len(), &data, &mut c, Mode::Jit, cfg);
                    let d = fault_diff(16, ei, &ci, e, &c);
                    if !d.is_empty() {
                        failures.push(format!("{body} seed {seed} [{name}]:\n{d}"));
                    }
                }
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    assert!(applied() > a0, "no record applied at a fault");
    assert!(YWB_KEPT.load(Ordering::Relaxed) > k0, "no halves kept");
    assert_eq!(
        YWB_RETRIES.load(Ordering::Relaxed),
        r0,
        "a block went again without YWB"
    );
}

/// i386 (WoW64) code: YMM0-7 only, the same faults from the i386 window (runs where the window
/// below 4 GiB can be mapped, on macOS in the signed runner).
#[test]
fn i386_faults_with_unstored_halves_report_the_interpreters_state() {
    if testkit::skip_i386() {
        return;
    }
    fault::install_guest_faults();
    let _g = testkit::lock();
    let w = testkit::window32();
    let (k0, r0) = (
        YWB_KEPT.load(Ordering::Relaxed),
        YWB_RETRIES.load(Ordering::Relaxed),
    );
    let run32 = |code: &[u8], s: &CpuState, mut cfg: Config| {
        // SAFETY: the i386 window is ours while we hold testkit::lock.
        unsafe {
            std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_LIMIT);
            std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
        }
        cfg.bits32 = true;
        let mut emu = Emulator::with_config(Mode::Jit, cfg);
        emu.add_exit(w.code + code.len() as u64);
        let mut c = s.clone();
        c.bits32 = 1;
        c.rip = w.code;
        // SAFETY: code, data and stack live in the i386 window.
        let e = unsafe { emu.run(&mut c) };
        (e, c)
    };
    let mut failures = Vec::new();
    for (pi, p) in PRODUCERS.iter().enumerate() {
        for f in FAULTING {
            let body = format!("{p}; {f}; nop").replace("%rdx", "%edx");
            let code = testkit::assemble(&format!(
                ".code32\n_p:\n{}\n_e:\n",
                body.replace("; ", "\n")
            ))
            .unwrap_or_else(|e| panic!("{body}: {e}"))
            .func("p")
            .to_vec();
            for seed in 0..2u64 {
                let mut rng = Rng(0x1386_6266 ^ (pi as u64) << 8 ^ seed);
                let mut data = Vec::new();
                let mut s = start(&mut rng, &mut data);
                for k in 0..16 {
                    s.gpr[k] &= 0xffff_ffff;
                }
                s.gpr[reg::RSP] = w.data + 0x8000;
                s.gpr[reg::RDX] = 0x10;
                let helper = Config {
                    interp_only: true,
                    ..Config::default()
                };
                let (ei, ci) = run32(&code, &s, helper);
                assert_eq!(ei, Exit::Fault(Fault::PageFault), "{body}: interpreter");
                for (name, cfg) in fault_configs() {
                    let (e, c) = run32(&code, &s, cfg);
                    let d = fault_diff(8, ei, &ci, e, &c);
                    if !d.is_empty() {
                        failures.push(format!("{body} seed {seed} [{name}]:\n{d}"));
                    }
                }
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    assert!(YWB_KEPT.load(Ordering::Relaxed) > k0, "no halves kept");
    assert_eq!(
        YWB_RETRIES.load(Ordering::Relaxed),
        r0,
        "a block went again without YWB"
    );
}

/// A NaN run's accumulator (the last pool register) is never taken for a zero upper half: YMM0's
/// copy and six results fill the other pool registers, so a VEX.128 write's zero half lands in
/// the last one; a run (checked operations with no saves) then reserves it as its accumulator, and
/// the next VEX.128 write after the run must not name it as a zero half.
#[test]
fn a_nan_runs_accumulator_is_never_a_zero_half() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let fill: Vec<String> = [2, 3, 4, 6, 7, 8]
        .iter()
        .map(|k| format!("vpaddd %ymm0,%ymm0,%ymm{k}"))
        .collect();
    let body = format!(
        "{}; vpaddd %xmm0,%xmm1,%xmm10; add %rcx,%rax; vaddps %xmm11,%xmm12,%xmm13; \
         vmulps %xmm11,%xmm12,%xmm14; vaddps %xmm11,%xmm14,%xmm15; add %rcx,%rax; \
         vpaddd %xmm0,%xmm1,%xmm5",
        fill.join("; ")
    );
    let f = compare(&body, 8);
    assert!(f.is_empty(), "{}", f.join("\n"));
}

// ---- the ARM64EC boundary: native calls out of a block with unstored upper halves ----

// A native ARM64EC callee and its entry thunk (as tests/statemap.rs): vmm_ywb_sum returns RCX + RDX
// in RAX and clobbers NZCV and v16-v31, the YWB pool included, as AAPCS64 lets any callee do.
macro_rules! ec_code {
    ($p:literal, $alt:literal) => {
        std::arch::global_asm!(
            ".text",
            ".p2align 4",
            concat!($p, "vmm_ywb_block:"),
            "9:",
            "stp x29, x30, [sp, #-16]!",
            "blr x9",
            "ldp x29, x30, [sp], #16",
            "ldr x16, [x28, #{resume}]",
            "br x16",
            ".p2align 4",
            ".word 0, 0, 0",
            concat!(".word (9b - ", $p, "vmm_ywb_sum) + 1"),
            concat!(".globl ", $p, "vmm_ywb_sum"),
            $alt,
            concat!($p, "vmm_ywb_sum:"),
            "add x8, x0, x1",
            "cmn x8, #1",
            "movi v16.16b, #0x5a",
            "movi v24.16b, #0x5a",
            "movi v25.16b, #0x5a",
            "movi v27.16b, #0x5a",
            "movi v30.16b, #0x5a",
            "movi v31.16b, #0x5a",
            "ret",
            resume = const std::mem::offset_of!(CpuState, resume),
        );
    };
}
#[cfg(target_os = "macos")]
ec_code!("_", ".alt_entry _vmm_ywb_sum");
#[cfg(not(target_os = "macos"))]
ec_code!("", "");

unsafe extern "C" {
    fn vmm_ywb_sum();
}

type Y = [u64; 4];

fn ymm(c: &CpuState, k: usize) -> Y {
    [c.xmm[k][0], c.xmm[k][1], c.ymmh[k][0], c.ymmh[k][1]]
}

fn add32(a: Y, b: Y) -> Y {
    std::array::from_fn(|i| {
        let lo = (a[i] as u32).wrapping_add(b[i] as u32);
        let hi = ((a[i] >> 32) as u32).wrapping_add((b[i] >> 32) as u32);
        u64::from(lo) | u64::from(hi) << 32
    })
}

/// x64 (ARM64EC): a native call out of a block whose YMM upper halves are only in the pool,
/// twice (the second return stays in generated code), then more 256-bit work and a load that
/// faults or not. The callee clobbers the pool registers, so a half kept across the call, or a
/// pool copy trusted after it, shows in the result; YWB keeps halves in this block (YWB_KEPT
/// moves) and ends the same as without it, at the fault too.
#[test]
fn x64_native_calls_out_of_a_ywb_block_keep_the_upper_halves() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let f = vmm_ywb_sum as *const () as u64;
    let code = {
        let o = testkit::assemble(&format!(
            ".globl _t\n_t:\n{}\n.globl _end\n_end:\n",
            format!(
                "mov $2, %r12d; \
                 0: vpaddd %ymm1,%ymm2,%ymm3; vpsubq %ymm4,%ymm5,%ymm6; \
                 movabs ${f:#x}, %rax; call *%rax; \
                 vpaddd %ymm3,%ymm6,%ymm7; vpxor %ymm3,%ymm6,%ymm8; dec %r12d; jnz 0b; \
                 vpaddd %ymm7,%ymm8,%ymm9; mov (%r8), %ecx; nop"
            )
            .replace("; ", "\n")
        ))
        .expect("asm");
        o.text[o.sym("t")..o.sym("end")].to_vec()
    };
    let w = testkit::window();
    // SAFETY: the window is ours while the testkit lock is held.
    unsafe {
        std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_LIMIT);
        std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
    }
    // the EC code map (bit (a >> 12) & 7 of byte a >> 15): the callee's page
    let len = (1usize << 48) >> 15;
    // SAFETY: a fresh anonymous mapping, unmapped below.
    let map = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            len,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_ANON | libc::MAP_PRIVATE | libc::MAP_NORESERVE,
            -1,
            0,
        )
    };
    assert_ne!(map, libc::MAP_FAILED);
    // SAFETY: inside the mapping.
    unsafe { *(map as *mut u8).add((f >> 15) as usize) |= 1 << ((f >> 12) & 7) };
    let end = w.code + code.len() as u64;
    let ec = |ywb: bool, avxq: u8| Config {
        inline_ec: true,
        fault_flags: true,
        statemap: true,
        ywb,
        avxq,
        ..Config::default()
    };
    let kept = YWB_KEPT.load(Ordering::Relaxed);
    let retries = YWB_RETRIES.load(Ordering::Relaxed);
    let mut rng = Rng(0x0079_7762_00ec);
    let mut failures = Vec::new();
    for round in 0..16 {
        let mut s = CpuState::new();
        for k in 0..16 {
            s.gpr[k] = rng.u64();
            s.xmm[k] = [rng.u64(), rng.u64()];
            s.ymmh[k] = [rng.u64(), rng.u64()];
        }
        s.gpr[4] = w.data + 0x8000;
        let faulting = round % 2 == 0;
        s.gpr[8] = if faulting { 0x10 } else { w.data + 0x100 };
        let [y1, y2, y4, y5] = [1, 2, 4, 5].map(|k| ymm(&s, k));
        let y3 = add32(y1, y2);
        let y6: Y = std::array::from_fn(|i| y5[i].wrapping_sub(y4[i]));
        let y7 = add32(y3, y6);
        let y8: Y = std::array::from_fn(|i| y3[i] ^ y6[i]);
        let y9 = add32(y7, y8);
        let want_exit = if faulting {
            Exit::Fault(Fault::PageFault)
        } else {
            Exit::Boundary(end)
        };
        let mut ends = Vec::new();
        for (what, cfg) in [
            ("ywb off", ec(false, 0)),
            ("ywb", ec(true, 0)),
            ("ywb avxq", ec(true, AVXQ_ALL)),
        ] {
            let mut emu = Emulator::with_config(Mode::Jit, cfg);
            emu.add_exit(end);
            emu.set_ec_bitmap(map as u64);
            let mut c = Box::new(s.clone());
            c.rip = w.code;
            // SAFETY: code, data and stack live in the window; the callee is this binary's.
            let e = unsafe { emu.run(&mut c) };
            let sum = s.gpr[1].wrapping_add(s.gpr[2]);
            let mut d = String::new();
            for (k, want) in [(3, y3), (6, y6), (7, y7), (8, y8), (9, y9)] {
                if ymm(&c, k) != want {
                    d += &format!(" ymm{k} {:x?} (want {want:x?})", ymm(&c, k));
                }
            }
            for k in [0, 1, 2, 4, 5, 10, 11, 12, 13, 14, 15] {
                if ymm(&c, k) != ymm(&s, k) {
                    d += &format!(" ymm{k} changed");
                }
            }
            if e != want_exit || c.gpr[0] != sum || c.gpr[12] != 0 {
                d += &format!(" {e:?} rax {:#x} r12 {:#x}", c.gpr[0], c.gpr[12]);
            }
            if !d.is_empty() {
                failures.push(format!("round {round} ({what}):{d}"));
            }
            ends.push(c);
        }
        for c in &ends[1..] {
            let diff = state_diff(&ends[0], c);
            if !diff.is_empty() {
                failures.push(format!(
                    "round {round}: ywb ends apart from ywb off:\n{diff}"
                ));
            }
        }
    }
    // SAFETY: the mapping made above, which no emulator reads any more.
    unsafe { libc::munmap(map, len) };
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    assert!(
        YWB_KEPT.load(Ordering::Relaxed) > kept,
        "no upper half was kept in the pool: the test proves nothing"
    );
    assert_eq!(YWB_RETRIES.load(Ordering::Relaxed), retries);
}

/// An in-place FMA231 into a pool register that held a VEX.128 write's zero half leaves that
/// register no longer zero: the next VEX.128 write must not take it for its zero half.
/// The zero half must be stored but still held, so unprotected at the FMA: four
/// more unstored halves make the FMA (which can raise) store the oldest one first.
#[test]
fn an_in_place_fma_clears_the_zero_register() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let mut f = Vec::new();
    for body in [
        "vaddps %xmm2,%xmm3,%xmm1; vpaddd %ymm0,%ymm0,%ymm6; vpaddd %ymm0,%ymm0,%ymm7; \
         vpaddd %ymm0,%ymm0,%ymm8; vpaddd %ymm0,%ymm0,%ymm9; vfmadd231ps %ymm4,%ymm5,%ymm1; \
         vaddps %xmm10,%xmm11,%xmm12; vmovdqu %ymm12,0x200(%rdi); vmovdqu %ymm1,0x220(%rdi)",
        "vaddps %xmm2,%xmm3,%xmm1; inc %ecx; vfmadd231ps %ymm4,%ymm5,%ymm1; \
         vaddps %xmm6,%xmm7,%xmm8; vmovdqu %ymm8,0x200(%rdi); vmovdqu %ymm1,0x220(%rdi)",
    ] {
        f.extend(compare(body, 8));
    }
    assert!(f.is_empty(), "{}", f.join("\n"));
}

/// Explicit fault exits (the #GP of a misaligned aligned move, translate.rs align_check) with
/// upper halves unstored: the fault stub's state is the interpreter's (the stub's mark, not the
/// signal path's record).
const MISALIGNED: &[&str] = &[
    "vmovaps (%rdx), %ymm3",
    "vmovdqa %ymm6, (%rdx)",
    "movaps (%rdx), %xmm3",
    "addps (%rdx), %xmm6",
];

#[test]
fn misaligned_faults_with_unstored_halves_report_the_interpreters_state() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let w = testkit::window();
    let (k0, r0) = (
        YWB_KEPT.load(Ordering::Relaxed),
        YWB_RETRIES.load(Ordering::Relaxed),
    );
    let mut failures = Vec::new();
    for (pi, p) in PRODUCERS.iter().enumerate() {
        for f in MISALIGNED {
            let body = format!("{p}; {f}; nop");
            let obj = code_of(&body);
            let code = &obj.text[obj.sym("t")..obj.sym("end")];
            for seed in 0..2u64 {
                let mut rng = Rng(0x7977_6267 ^ (pi as u64) << 8 ^ seed);
                let mut data = Vec::new();
                let mut s = start(&mut rng, &mut data);
                s.gpr[reg::RSP] = w.data + 0x8000;
                s.gpr[reg::RDX] = w.data + 0x108;
                let helper = Config {
                    interp_only: true,
                    ..Config::default()
                };
                let mut ci = s.clone();
                let (ei, _) = run(code, code.len(), &data, &mut ci, Mode::Jit, helper);
                assert_eq!(
                    ei,
                    Exit::Fault(Fault::GeneralProtection),
                    "{body}: interpreter"
                );
                for (name, cfg) in fault_configs() {
                    let mut c = s.clone();
                    let (e, _) = run(code, code.len(), &data, &mut c, Mode::Jit, cfg);
                    let d = fault_diff(16, ei, &ci, e, &c);
                    if !d.is_empty() {
                        failures.push(format!("{body} seed {seed} [{name}]:\n{d}"));
                    }
                }
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    assert!(YWB_KEPT.load(Ordering::Relaxed) > k0, "no halves kept");
    assert_eq!(
        YWB_RETRIES.load(Ordering::Relaxed),
        r0,
        "a block went again without YWB"
    );
}

/// i386: the same misaligned fault exits from the i386 window (YMM0-7; runs where the window
/// below 4 GiB can be mapped, on macOS in the signed runner).
#[test]
fn i386_misaligned_faults_with_unstored_halves_report_the_interpreters_state() {
    if testkit::skip_i386() {
        return;
    }
    fault::install_guest_faults();
    let _g = testkit::lock();
    let w = testkit::window32();
    let run32 = |code: &[u8], s: &CpuState, mut cfg: Config| {
        // SAFETY: the i386 window is ours while we hold testkit::lock.
        unsafe {
            std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_LIMIT);
            std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
        }
        cfg.bits32 = true;
        let mut emu = Emulator::with_config(Mode::Jit, cfg);
        emu.add_exit(w.code + code.len() as u64);
        let mut c = s.clone();
        c.bits32 = 1;
        c.rip = w.code;
        // SAFETY: code, data and stack live in the i386 window.
        let e = unsafe { emu.run(&mut c) };
        (e, c)
    };
    let mut failures = Vec::new();
    for (pi, p) in PRODUCERS.iter().enumerate() {
        for f in MISALIGNED {
            let body = format!("{p}; {f}; nop").replace("%rdx", "%edx");
            let code = testkit::assemble(&format!(
                ".code32\n_p:\n{}\n_e:\n",
                body.replace("; ", "\n")
            ))
            .unwrap_or_else(|e| panic!("{body}: {e}"))
            .func("p")
            .to_vec();
            for seed in 0..2u64 {
                let mut rng = Rng(0x1386_6267 ^ (pi as u64) << 8 ^ seed);
                let mut data = Vec::new();
                let mut s = start(&mut rng, &mut data);
                for k in 0..16 {
                    s.gpr[k] &= 0xffff_ffff;
                }
                s.gpr[reg::RSP] = w.data + 0x8000;
                s.gpr[reg::RDX] = w.data + 0x108;
                let helper = Config {
                    interp_only: true,
                    ..Config::default()
                };
                let (ei, ci) = run32(&code, &s, helper);
                assert_eq!(
                    ei,
                    Exit::Fault(Fault::GeneralProtection),
                    "{body}: interpreter"
                );
                for (name, cfg) in fault_configs() {
                    let (e, c) = run32(&code, &s, cfg);
                    let d = fault_diff(8, ei, &ci, e, &c);
                    if !d.is_empty() {
                        failures.push(format!("{body} seed {seed} [{name}]:\n{d}"));
                    }
                }
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

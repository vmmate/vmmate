//! \`Config::x87_neon_fcomi\` (\`VMMATE_X86_X87_NEON_FCOMI\`,
//! docs/designs/x86-x87-static.md "NEON part D1"): FCOMI/FCOMIP/FUCOMI/FUCOMIP leave their flags
//! known and in host NZCV for the Jcc, SETcc or CMOVcc after them, and join x87 runs. Every
//! ordering (less, greater, equal, unordered with a quiet and a signalling NaN on either side),
//! signed zeros, denormals, infinities and kept 80-bit values, both compare kinds and both pop
//! forms, each condition that reads CF, ZF or PF (and the ones that read the cleared OF/SF),
//! against the interpreter and the per-op code without the switch: EFLAGS, the x87 state (FSW,
//! tags, stack), MXCSR and memory; i386 (where the window below 4 GiB can be mapped, on macOS
//! in the signed runner) and x64.

use std::sync::atomic::Ordering::Relaxed;
use vmmate_x86::jit::{self, Config};
use vmmate_x86::testkit::{self, Case, Snap};
use vmmate_x86::{Fault, Mode};

/// \`FC\`/\`FCP\`: the compare and its popping form; \`JCC\`, \`SETCC\`, \`CMOVCC\`: the condition.
/// Data: 80-bit values at 0x40 (pushed first: ST(1)) and 0x50 (ST(0)), doubles at 0x80, 0x88,
/// 0x90, an i32 at 0xc0.
const BODIES: &[&str] = &[
    // per-op: the Jcc right after, with and without the pop
    "fldt 0x40(B); fldt 0x50(B); FC %st(1), %st; JCC 1f; or $1, %eax; 1: fstp %st(0); \
     fstp %st(0)",
    "fldt 0x40(B); fldt 0x50(B); FCP %st(1), %st; JCC 1f; or $1, %eax; 1: fstp %st(0)",
    // a non-flag x87 instruction between the compare and the Jcc (the flags stay known)
    "fldt 0x40(B); fldt 0x50(B); FCP %st(1), %st; fstp %st(0); JCC 1f; or $1, %eax; 1: nop",
    // SETcc and CMOVcc right after
    "fldt 0x40(B); fldt 0x50(B); FC %st(1), %st; SETCC %dl; fstp %st(0); fstp %st(0)",
    "fldt 0x40(B); fldt 0x50(B); mov $7, %ecx; FCP %st(1), %st; CMOVCC %ecx, %edx; \
     fstp %st(0)",
    // an empty ST(1): the stack fault (IE with SF, C1 = 0; masked: unordered flags, the pop
    // form pops; unmasked: #MF at the next x87 instruction), per-op and as a run's guard
    "fldt 0x50(B); FC %st(1), %st; JCC 1f; or $1, %eax; 1: fstp %st(0)",
    "fldl 0x88(B); FCP %st(1), %st; JCC 1f; or $1, %eax; 1: nop",
    // a Jcc chain (the block goes on after the first one into the second)
    "fldt 0x40(B); fldt 0x50(B); FC %st(1), %st; JCC 1f; jne 2f; or $1, %eax; jmp 2f; \
     1: or $2, %eax; 2: fstp %st(0); fstp %st(0)",
    // runs: loads, the compare and a pop, then the Jcc after the run
    "fldl 0x80(B); fldl 0x88(B); FCP %st(1), %st; fstp %st(0); JCC 1f; or $1, %eax; 1: nop",
    "fldl 0x80(B); fldl 0x88(B); fmull 0x90(B); FC %st(1), %st; fxch %st(1); fstp %st(0); \
     fstp %st(0); JCC 1f; or $1, %eax; 1: nop",
    "fldl 0x80(B); fldl 0x88(B); FC %st(1), %st; JCC 1f; or $1, %eax; 1: fstp %st(0); \
     fstp %st(0)",
    // arithmetic, then the compare last in its run and the Jcc on NZCV (the "checked" config's
    // FPSR test at the run's end comes after the FCMP)
    "fldl 0x80(B); fldl 0x88(B); fmull 0x90(B); FC %st(1), %st; JCC 1f; or $1, %eax; \
     1: fstp %st(0); fstp %st(0)",
    // a run with an integer instruction (G1) before the compare, and one storing before it
    "fldl 0x80(B); mov 0xc0(B), %ecx; fldl 0x88(B); fmul %st(1), %st; FCP %st(1), %st; \
     fstp %st(0); JCC 1f; or $1, %eax; 1: nop",
    "fldl 0x80(B); fsts 0x200(B); fldl 0x88(B); fadd %st(1), %st; FCP %st(1), %st; \
     fstp %st(0); JCC 1f; or $1, %eax; 1: nop",
];

const JCCS: &[&str] = &[
    "b", "ae", "be", "a", "e", "ne", "p", "np", "l", "ge", "le", "g", "s", "o",
];

/// 80-bit values: (significand, sign/exponent).
const ONE: (u64, u16) = (1 << 63, 0x3fff);
const VALS: &[(u64, u16)] = &[
    ONE,
    (1 << 63, 0x4000),               // 2
    (1 << 63, 0xbfff),               // -1
    (0, 0),                          // +0
    (0, 0x8000),                     // -0
    (1 << 63, 0x3c01),               // 2^-1022, a double's smallest normal
    (1, 0),                          // an x87 denormal (DE)
    (1 << 63, 0x7fff),               // +inf
    (1 << 63, 0xffff),               // -inf
    (0xc000_0000_0000_0000, 0x7fff), // QNaN
    (0xa000_0000_0000_0000, 0x7fff), // SNaN
    ((1 << 63) | 1, 0x3fff),         // 1 + 2^-63: a kept value whose double is 1
];

/// Doubles for the run bodies (0x80, 0x88; 0x90 = 1.5).
const DBLS: &[f64] = &[
    1.0,
    2.0,
    -1.0,
    0.0,
    -0.0,
    1e-310,
    f64::INFINITY,
    f64::NEG_INFINITY,
    f64::NAN,
    3.0,
];

fn asm(body: &str, bits32: bool) -> Vec<u8> {
    let b = if bits32 { "%ebx" } else { "%rbx" };
    let src = format!(
        "{}_p:\n{}\n_e:\n",
        if bits32 { ".code32\n" } else { "" },
        body.replace("(B)", &format!("({b})")).replace("; ", "\n")
    );
    testkit::assemble(&src)
        .expect("assemble")
        .func("p")
        .to_vec()
}

fn window(bits32: bool) -> testkit::Window {
    if bits32 {
        testkit::window32()
    } else {
        testkit::window()
    }
}

struct Out {
    r: Result<(Snap, Vec<u8>), Fault>,
    x87: String,
    cw_sw: u32,
    rip: u64,
    mxcsr: u64,
}

fn run(bits32: bool, code: &[u8], data: &[u8], mxcsr: u64, mode: Mode, cfg: Config) -> Out {
    let w = window(bits32);
    let mut s = Snap {
        rflags: 0x202,
        mxcsr,
        ..Snap::default()
    };
    s.gpr[3] = w.data;
    s.gpr[4] = w.data + 0x8000;
    let case = Case {
        name: "x87_fcomi",
        code,
        data,
        snap: s,
        flag_mask: 0,
    };
    let r = if bits32 {
        testkit::run_emulated32(&case, mode, cfg)
    } else {
        testkit::run_emulated(&case, mode, cfg)
    };
    let mut c = testkit::last_state();
    for k in 0..8 {
        if c.x87.exact_mask & (0x101 << k) == 0 {
            c.x87.exact_m[k] = 0;
            c.x87.exact_se[k] = 0;
        }
    }
    Out {
        r,
        x87: format!("{:?}", c.x87),
        cw_sw: c.x87_cw_sw,
        rip: c.rip,
        mxcsr: c.mxcsr as u64,
    }
}

/// \`a\` (the reference) against \`b\`: the same state, EFLAGS included; MXCSR exactly when
/// \`exact\`, else a superset of the reference's flags (the x87 fast paths leave the host's PE).
fn agree(what: &str, a: &Out, b: &Out, exact: bool) {
    match (&a.r, &b.r) {
        (Ok(x), Ok(y)) => {
            let mut y = y.clone();
            if !exact && y.0.mxcsr & x.0.mxcsr & 0x3f == x.0.mxcsr & 0x3f {
                y.0.mxcsr = (y.0.mxcsr & !0x3f) | (x.0.mxcsr & 0x3f);
            }
            let d = testkit::diff(x, &y, 0);
            assert!(d.is_empty(), "{what}:\n{d}");
            assert_eq!(x.0.rflags, y.0.rflags, "{what}: EFLAGS");
            if exact {
                assert_eq!(x.0.mxcsr, y.0.mxcsr, "{what}: MXCSR");
            }
        }
        (Err(f), Err(g)) => {
            assert_eq!(f, g, "{what}: fault");
            assert_eq!(a.rip, b.rip, "{what}: fault RIP");
            if exact {
                assert_eq!(a.mxcsr, b.mxcsr, "{what}: MXCSR at the fault");
            }
        }
        (x, y) => panic!("{what}: {:?} vs {:?}", x.as_ref().err(), y.as_ref().err()),
    }
    assert_eq!((&a.x87, a.cw_sw), (&b.x87, b.cw_sw), "{what}: x87 state");
}

/// xtajit's all-on set with the x87 runs (\`=2\`, G1, NEON, part E with X87_RANGE).
fn all_on(bits32: bool) -> Config {
    let t1 = Config::default().with_levers("x87_t1").unwrap();
    Config {
        native_fpcr: true,
        ec_ret_slot: true,
        fault_flags: true,
        split_lock_exact: true,
        fp_exceptions: vmmate_x86::fpx::Switch::On,
        x87_f64: true,
        x87_range: true,
        x87_static: true,
        x87_static_arith: true,
        x87_short: true,
        x87_g1: true,
        x87_neon: true,
        x87_neon_zone: true,
        bits32,
        ..t1.with_levers("every").unwrap()
    }
}

/// (name, the switch off, the switch on): all-on with runs, the per-op code alone (no double
/// runs), the default levers plus the switch's own.
fn configs(bits32: bool) -> Vec<(&'static str, Config, Config)> {
    let a = all_on(bits32);
    let perop = Config {
        x87_f64: false,
        x87_static: false,
        x87_static_arith: false,
        x87_short: false,
        x87_g1: false,
        x87_neon_zone: false,
        ..a
    };
    // (without X87_RANGE's certificates a run checks FPSR at its end: the TST that the ComI's
    // write-back restores NZCV after)
    let checked = Config {
        x87_range: false,
        ..a
    };
    let d = Config {
        bits32,
        ..Config::default()
    };
    let on = |c: Config| Config {
        x87_neon_fcomi: true,
        x87_count_joins: true,
        ..c
    };
    vec![
        ("all-on", a, on(a)),
        ("per-op", perop, on(perop)),
        ("checked", checked, on(checked)),
        (
            "default",
            d,
            Config {
                x87_count_joins: true,
                ..d.with_levers("x87_neon_fcomi").expect("the lever")
            },
        ),
    ]
}

fn data(st1: (u64, u16), st0: (u64, u16), d1: f64, d0: f64, cw: u16) -> Vec<u8> {
    let mut d = vec![0u8; 0x400];
    d[0x40..0x48].copy_from_slice(&st1.0.to_le_bytes());
    d[0x48..0x4a].copy_from_slice(&st1.1.to_le_bytes());
    d[0x50..0x58].copy_from_slice(&st0.0.to_le_bytes());
    d[0x58..0x5a].copy_from_slice(&st0.1.to_le_bytes());
    d[0x80..0x88].copy_from_slice(&d1.to_le_bytes());
    d[0x88..0x90].copy_from_slice(&d0.to_le_bytes());
    d[0x90..0x98].copy_from_slice(&1.5f64.to_le_bytes());
    d[0xc0..0xc4].copy_from_slice(&5i32.to_le_bytes());
    d[0x3f0..0x3f2].copy_from_slice(&cw.to_le_bytes());
    d
}

fn body(t: &str, fc: &str, cc: &str) -> String {
    t.replace("FCP", &format!("{fc}p"))
        .replace("FC", fc)
        .replace("JCC", &format!("j{cc}"))
        .replace("SETCC", &format!("set{cc}"))
        .replace("CMOVCC", &format!("cmov{cc}"))
}

fn counters() -> [u64; 3] {
    [
        jit::X87_F64_RUNS.load(Relaxed),
        jit::X87_G1_RETRIES.load(Relaxed),
        jit::X87_STATIC_RETRIES.load(Relaxed),
    ]
}

/// Every body, compare, condition and operand pair under the control words \`cws\` (the
/// interpreter, then each config off and on).
fn differential(bits32: bool) {
    jit::fault::install_guest_faults();
    let _g = testkit::lock();
    let c0 = counters();
    let mut cases = 0;
    // (runs joined with the switch, per body and config: `Config::x87_count_joins`)
    let mut joined = vec![[0u64; 4]; BODIES.len()];
    // X87_FCOMI_SAMPLE=n: one operand pair in n per body, compare and condition (default 6;
    // 1: every pair, about 20 minutes in a debug build)
    let sample: usize = std::env::var("X87_FCOMI_SAMPLE")
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|&n| n > 0)
        .unwrap_or(6);
    for (bn, t) in BODIES.iter().enumerate() {
        let runs = t.starts_with("fldl");
        let pairs: Vec<(usize, usize)> = if runs {
            (0..DBLS.len())
                .flat_map(|a| (0..DBLS.len()).map(move |b| (a, b)))
                .collect()
        } else {
            (0..VALS.len())
                .flat_map(|a| (0..VALS.len()).map(move |b| (a, b)))
                .collect()
        };
        for fc in ["fcomi", "fucomi"] {
            for (cn, cc) in JCCS.iter().enumerate() {
                // (CMOV/SETcc and the chain: the CF/ZF/PF conditions only)
                if (t.contains("SETCC") || t.contains("CMOVCC") || t.contains("jne 2f")) && cn >= 8
                {
                    continue;
                }
                let code = asm(&body(t, fc, cc), bits32);
                for &(a, b) in &pairs {
                    if (7 * a + 3 * b + cn + bn + fc.len()) % sample != 0 {
                        continue;
                    }
                    // (masked; IE unmasked: an unordered FCOMI's pending #MF at the next x87
                    // instruction; DE unmasked: a denormal operand's, or FLD m64's; PC 24) on
                    // a sample of the pairs
                    // (Windows' 0x27f first: a run's guard admits only it and PC 24 with PE;
                    // FNINIT's 0x37f keeps every run on the per-op code)
                    let cws: &[u16] = if (a + 3 * b + cn) % 5 == 0 {
                        &[0x27f, 0x37f, 0x27e, 0x27d, 0x07f]
                    } else {
                        &[0x27f]
                    };
                    for &cw in cws {
                        let mx = [0x9fc0, 0x1f80, 0x1fc0, 0x1f80, 0x9f80, 0x1f80][(a + b) % 6];
                        let d = if runs {
                            data(ONE, ONE, DBLS[a], DBLS[b], cw)
                        } else {
                            data(VALS[a], VALS[b], 0.0, 0.0, cw)
                        };
                        let what =
                            format!("body {bn} {fc} j{cc} pair ({a},{b}) cw {cw:#x} mxcsr {mx:#x}");
                        let mut code = code.clone();
                        if cw != 0x37f {
                            // fldcw 0x3f0(B) first
                            let mut p = asm("fldcw 0x3f0(B)", bits32);
                            p.extend_from_slice(&code);
                            code = p;
                        }
                        let i = run(bits32, &code, &d, mx, Mode::Interp, Config::default());
                        for (cn, (name, off, on)) in configs(bits32).into_iter().enumerate() {
                            let x = run(bits32, &code, &d, mx, Mode::Jit, off);
                            let j = jit::X87_F64_JOINS.load(Relaxed);
                            let y = run(bits32, &code, &d, mx, Mode::Jit, on);
                            joined[bn][cn] += jit::X87_F64_JOINS.load(Relaxed) - j;
                            agree(
                                &format!("{what} [{name}] interpreter vs off"),
                                &i,
                                &x,
                                false,
                            );
                            agree(&format!("{what} [{name}] interpreter vs on"), &i, &y, false);
                            agree(&format!("{what} [{name}] off vs on"), &x, &y, true);
                            cases += 1;
                        }
                    }
                }
            }
        }
    }
    let c = counters();
    eprintln!(
        "x87_fcomi differential (bits32 {bits32}): {cases} cases, runs {} (joined with the \
         switch, per body and config: {joined:?}) G1 retries {} static retries {}",
        c[0] - c0[0],
        c[1] - c0[1],
        c[2] - c0[2]
    );
    // (a pass ran to its join in every run body with two operands, under all-on and the
    // checked config)
    let names: Vec<_> = configs(bits32).iter().map(|c| c.0).collect();
    for (bn, t) in BODIES.iter().enumerate() {
        if !t.starts_with("fldl 0x80(B)") {
            continue;
        }
        for name in ["all-on", "checked"] {
            let cn = names.iter().position(|&n| n == name).unwrap();
            assert!(
                joined[bn][cn] > 0,
                "body {bn} [{name}]: no run joined: {joined:?}"
            );
        }
    }
    assert_eq!(c[1], c0[1], "G1 retries");
    assert_eq!(c[2], c0[2], "static retries");
}

#[test]
fn x87_fcomi_matches_x64() {
    differential(false);
}

#[test]
fn x87_fcomi_matches_i386() {
    if testkit::skip_i386() {
        return;
    }
    differential(true);
}

/// Words on the fast path through B.cond fall-throughs (x87_static.rs \`fast_path_on\`), and the
/// BLs among them (the condition helper's and the zone close's \`stub_fpcr\`).
fn fast_path(words: &[u32]) -> (usize, usize) {
    let (mut i, mut n, mut bl) = (0usize, 0, 0);
    let mut seen = vec![false; words.len()];
    while i < words.len() && !seen[i] {
        seen[i] = true;
        let w = words[i];
        n += 1;
        bl += (w & 0xfc00_0000 == 0x9400_0000) as usize;
        if w >> 16 == 0
            || w & 0xffe0_001f == 0xd420_0000
            || w & 0xffff_fc1f == 0xd65f_0000
            || w & 0xffff_fc1f == 0xd61f_0000
        {
            break;
        }
        if w & 0xfc00_0000 == 0x1400_0000 {
            i = (i as isize + ((w << 6) as i32 >> 6) as isize) as usize;
            continue;
        }
        if w & 0xff00_0010 == 0x5400_0000 {
            let t = (i as isize + ((w << 8) as i32 >> 13) as isize) as usize;
            if w & 0xf == 0xe || (t > i + 1 && t <= words.len() && words[t - 1] == 0) {
                i = t;
                continue;
            }
        }
        i += 1;
    }
    (n, bl)
}

/// The tgap fucomi kernel's block (FUCOMI + JBE), FUCOMIP + FSTP ST(0) + JA,
/// and the same after two loads (a run with the switch), i386 and x64, xtajit's all-on set: the
/// fast path's words and BLs without and with the switch; with it no condition helper.
#[test]
fn x87_fcomi_words() {
    let _g = testkit::lock();
    let w = testkit::window();
    // (name, body, whether the switch takes a condition helper call out of the block)
    let blocks = [
        (
            "fucomi+jbe",
            "fucomi %st(1), %st; jbe 1f; incl %ebx; 1: nop",
            true,
        ),
        (
            "fucomip+fstp+ja",
            "fucomip %st(1), %st; fstp %st(0); ja 1f; incl %ebx; 1: nop",
            true,
        ),
        (
            "fld+fld+fucomip+fstp+jbe",
            "fldl 0x40(B); fldl 0x48(B); fucomip %st(1), %st; fstp %st(0); jbe 1f; incl %ebx; \
             1: nop",
            true,
        ),
        (
            "fcomi+jb",
            "fcomi %st(1), %st; jb 1f; incl %ebx; 1: nop",
            true,
        ),
        (
            "fcomi+je",
            "fcomi %st(1), %st; je 1f; incl %ebx; 1: nop",
            false,
        ),
        (
            "fucomi+jp",
            "fucomi %st(1), %st; jp 1f; incl %ebx; 1: nop",
            false,
        ),
    ];
    // (under the forced NZCV-CARRIER, the block's edge after the compare without the
    // switch is carrier_dynamic's kind chain and the materialize helper: its BL is the measure
    // there too)
    let carrier = jit::has_flagm()
        && std::env::var("VMMATE_X86_LEVERS_FORCE")
            .is_ok_and(|v| v.split(',').any(|l| l.trim() == "nzcv_carrier"));
    for bits32 in [true, false] {
        for (name, body, helper) in blocks {
            let code = asm(body, bits32);
            // SAFETY: the window's code region, under the lock.
            unsafe {
                let c = std::slice::from_raw_parts_mut(w.code as *mut u8, code.len() + 16);
                c.fill(0xcc);
                c[..code.len()].copy_from_slice(&code);
            }
            let mut got = Vec::new();
            for on in [false, true] {
                let r0 = jit::X87_F64_RUNS.load(Relaxed);
                let mut j = jit::Jit::new(Config {
                    x87_neon_fcomi: on,
                    ..all_on(bits32)
                });
                assert!(jit::compile_now(&mut j, w.code), "{name}: translates");
                let (_, words) = jit::test_block_host(&j, w.code).expect("the block");
                let (n, _) = fast_path(&words);
                let bl = words
                    .iter()
                    .filter(|&&w| w & 0xfc00_0000 == 0x9400_0000)
                    .count();
                got.push((n, bl, jit::X87_F64_RUNS.load(Relaxed) - r0));
            }
            eprintln!(
                "x87_fcomi_words {name} (bits32 {bits32}): fast path {} words, {} BL in the \
                 block, {} runs -> {} words, {} BL, {} runs",
                got[0].0, got[0].1, got[0].2, got[1].0, got[1].1, got[1].2
            );
            // (without the switch the walk takes the first B.AL of the condition's kind chain,
            // so it undercounts the path to the helper: there the helper's BL is the measure)
            if helper || carrier {
                assert!(
                    got[1].1 < got[0].1,
                    "{name}: the condition helper's BL: {got:?}"
                );
            } else {
                assert!(
                    got[1].0 <= got[0].0 && got[1].1 <= got[0].1,
                    "{name}: {got:?}"
                );
            }
        }
    }
}

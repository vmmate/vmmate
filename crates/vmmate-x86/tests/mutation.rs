//! Per-instruction translation checks with mutation (x86-emulator.md 10.19).
//! Each instruction form runs from many random states
//! in the interpreter and in the JIT, and the final registers, defined flags, MXCSR, XMM and
//! memory must agree (the check; x87 forms end with FNSAVE, which brings the x87 state into
//! memory). The states start after a flag producer the interpreter ran (every lazy-flags kind
//! and size, as a previous block leaves them), with edge values in the producer's operands,
//! the XMM registers, memory and the x87 control word.
//!
//! Then the check is shown to have teeth: every host word the translator emitted for the
//! form's instruction is broken in turn (a NOP in its place, the condition inverted, a source
//! or destination register changed: `jit::mutate_word`), and the same states must tell each
//! broken translation from the interpreter ("wrong"), or show it calling the interpreter
//! helper more often than the unbroken one (a fast path broken into its fallback: "only
//! slower"). The rest survive; nearly all are equivalent (a check that only routes to a
//! fallback stub, a lazy-flags operand the kind never reads, a flag the form leaves undefined,
//! a store of a value already there), and each form's count is bounded: a change that adds
//! unchecked code to a translation fails here until the bound is raised on purpose.
//! An x87 instruction's words include its out-of-line tail (cold cases and the helper call
//! at the block end, translate/x87.rs): most of the x87 forms' survivors are there, in cold
//! cases the random states rarely reach (directed rounding steps, kept 80-bit values, FILD
//! m64 beyond 2^53), which tests/x87_exact.rs and game_forms.rs cover by construction.
//!
//! Broken code may crash or hang the process, so mutants run in a child process of this test
//! binary (one per form). A child is restarted after a mutant that crashed it, hung it (no
//! output for 20 s: killed) or left the unbroken translation disagreeing with the interpreter
//! (a stray store: checked after every mutant); such a mutant counts as wrong. The outcome
//! of every mutant is deterministic (see FORMS): a bound that fails is a change in the
//! translation, not load or luck.
//! `VMMATE_X86_MUTATION_STATES=<n>` (default: one per flag producer) for longer campaigns and
//! `VMMATE_X86_MUTATION_SURVIVORS=1` to list every survivor with its word.

use std::io::Write;
use std::sync::atomic::Ordering;
use vmmate_x86::jit::{
    Config, HELPER_PROFILE, MUTATE, MUTATE_MEASURE, MUTATE_RECORDS, MUTATE_WORDS, helper_profile,
    mutate_word,
};
use vmmate_x86::testkit::{self, Case, Rng};
use vmmate_x86::{Emulator, Mode};

#[path = "common/mutation_forms.rs"]
mod mutation_forms;
use mutation_forms::FORMS;

/// Flag producers one of which the interpreter runs before a case starts (or none: flags
/// as RFLAGS holds them), so the form meets lazy flags of every kind and operand size, as
/// after a previous block (a translation decodes them at run time; with the materialized
/// state alone that code never runs and its mutants all survive). R14/R15 only (the inputs
/// and the result), plus CL for counts and XMM14/15.
fn producers() -> &'static [String] {
    static P: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    P.get_or_init(|| {
        let mut v = vec![String::new(), "comisd %xmm14,%xmm15".to_string()];
        let regs = |sz: &str| match sz {
            "b" => ("%r14b", "%r15b"),
            "w" => ("%r14w", "%r15w"),
            "l" => ("%r14d", "%r15d"),
            _ => ("%r14", "%r15"),
        };
        for sz in ["b", "w", "l", "q"] {
            let (a, b) = regs(sz);
            for op in [
                "add", "sub", "cmp", "adc", "sbb", "and", "or", "xor", "test", "xadd",
            ] {
                v.push(format!("{op}{sz} {a},{b}"));
            }
            for op in ["inc", "dec", "neg", "mul"] {
                v.push(format!("{op}{sz} {b}"));
            }
            for op in ["shl", "shr", "sar", "rol", "ror"] {
                v.push(format!("{op}{sz} %cl,{b}"));
                v.push(format!("{op}{sz} $1,{b}"));
                v.push(format!("{op}{sz} $3,{b}"));
            }
            if sz != "b" {
                for op in ["imul", "bt", "bsf", "popcnt", "tzcnt", "lzcnt"] {
                    v.push(format!("{op}{sz} {a},{b}"));
                }
                v.push(format!("shld{sz} $5,{a},{b}"));
            }
        }
        v
    })
}

/// Floating-point edge values: quiet and signalling NaNs of both signs, infinities, zeros,
/// the smallest denormal, the integer conversion limits, ordinary values.
const F64_EDGES: [u64; 12] = [
    0x7ff8_0000_0000_0001,
    0xfff8_0000_0000_0000,
    0x7ff0_0000_0000_0001,
    0x7ff0_0000_0000_0000,
    0xfff0_0000_0000_0000,
    0x0000_0000_0000_0000,
    0x8000_0000_0000_0000,
    0x0000_0000_0000_0001,
    0x43e0_0000_0000_0000,
    0xc3e0_0000_0000_0000,
    0x3ff0_0000_0000_0000,
    0xc000_0000_0000_0000,
];
const F32_EDGES: [u32; 12] = [
    0x7fc0_0001,
    0xffc0_0000,
    0x7fa0_0001,
    0x7f80_0000,
    0xff80_0000,
    0x0000_0000,
    0x8000_0000,
    0x0000_0001,
    0x4f00_0000,
    0xcf00_0000,
    0x3f80_0000,
    0xc000_0000,
];

type Res = Result<(testkit::Snap, Vec<u8>), vmmate_x86::Fault>;

fn states() -> u64 {
    std::env::var("VMMATE_X86_MUTATION_STATES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(producers().len() as u64)
}

/// MXCSR's PE (bit 5, 0x20) and IE (bit 0, 0x01): the only flags x87 fast paths may add.
const MX_X87_EXTRA: u64 = 0x21;

/// The JIT's x87 code runs on the host FPU, whose flags are MXCSR's while generated code
/// runs: an x87 instruction may add PE (for an inexact result) or IE (for a signalling NaN)
/// to MXCSR's, where x86 leaves MXCSR alone (x86-emulator.md 10.19: a known deviation,
/// invisible to 32-bit `_statusfp`, which ORs both words). For the x87 forms the JIT's MXCSR
/// may be a superset of the interpreter's in PE and IE (`0x21`) only; every other flag (ZE,
/// OE, UE, and DE where tracked) and control bit must match exactly, so a mutant that leaks
/// host OFC/UFC/DZC into MXCSR is caught.
fn x87_mxcsr(form: usize, oracle: &Res, emu: &mut Res) {
    if let (true, Ok(o), Ok(e)) = (FORMS[form].0.contains("fnsave"), oracle, emu)
        && e.0.mxcsr & o.0.mxcsr & MX_X87_EXTRA == o.0.mxcsr & MX_X87_EXTRA
    {
        e.0.mxcsr = e.0.mxcsr & !MX_X87_EXTRA | o.0.mxcsr & MX_X87_EXTRA;
    }
}

fn same(a: &Res, b: &Res, mask: u64) -> bool {
    match (a, b) {
        (Ok(x), Ok(y)) => testkit::diff(x, y, mask).is_empty(),
        (Err(x), Err(y)) => x == y,
        _ => false,
    }
}

/// Assembled once per process; a child takes the parent's bytes from its environment
/// (`VMMATE_X86_MUTANT_CODE`: `source=hex` lines), which keeps clang out of each restart.
fn code_of(src: &str) -> Vec<u8> {
    static CODES: std::sync::Mutex<Vec<(String, Vec<u8>)>> = std::sync::Mutex::new(Vec::new());
    let mut codes = CODES.lock().unwrap();
    if codes.is_empty()
        && let Ok(v) = std::env::var("VMMATE_X86_MUTANT_CODE")
    {
        for l in v.lines() {
            let (s, h) = l.rsplit_once('=').unwrap();
            let b = (0..h.len() / 2)
                .map(|k| u8::from_str_radix(&h[2 * k..2 * k + 2], 16).unwrap())
                .collect();
            codes.push((s.to_string(), b));
        }
    }
    if let Some((_, b)) = codes.iter().find(|(s, _)| s == src) {
        return b.clone();
    }
    let b = testkit::assemble(src)
        .unwrap_or_else(|e| panic!("{src}: {e}"))
        .text;
    codes.push((src.to_string(), b.clone()));
    b
}

/// The assembled form and producers for a child's environment.
fn codes_env(form: usize) -> String {
    std::iter::once(FORMS[form].0)
        .chain(
            producers()
                .iter()
                .map(|p| p.as_str())
                .filter(|p| !p.is_empty()),
        )
        .map(|s| {
            let h: String = code_of(s).iter().map(|b| format!("{b:02x}")).collect();
            format!("{s}={h}\n")
        })
        .collect()
}

/// A starting state: registers, data and the flag producer run first (its code; empty: none).
#[derive(Clone)]
struct State {
    snap: testkit::Snap,
    data: Vec<u8>,
    producer: Vec<u8>,
}

/// Directed states appended to each x87 form's random states ([`cases`]) so the
/// MXCSR-leak range screens and cold arms (`F32Wide`, `ArWide`, `Zdiv`, `StI`'s exponent
/// screen) are reached without disturbing the random stream. In `testkit::random_snap`,
/// `RBX = window().data` (offset `0x0` into `data`) and `RDI = window().data + 0x400`, so
/// `0x10`/`0x14`/`0x18(%rbx)` live at `data[0x10..]`, `data[0x14..]`, `data[0x18..]` and the
/// `fldcw 0x380(%rdi)` control word at `data[0x780..0x782]`.
fn append_x87_directed(src: &str, v: &mut Vec<State>) {
    const CWS: [u16; 2] = [0x027f, 0x037f];
    const DBL_PAIRS: [(f64, f64); 17] = [
        // overflow / huge
        (
            f64::from_bits(0x7fe8_0000_0000_0000), // 1.5 * 2^1023
            f64::from_bits((1023u64 + 600) << 52), // 2^600
        ),
        (f64::MAX, -f64::MAX),
        (
            f64::from_bits((1023u64 + 600) << 52), // 2^600
            f64::from_bits((1023u64 + 600) << 52), // 2^600
        ),
        (
            f64::from_bits((1023u64 + 1023) << 52), // 2^1023
            -f64::MAX,
        ),
        (1e300, 1e-300), // div overflow
        // underflow / tiny
        (
            f64::from_bits((1023u64 - 600) << 52), // 2^-600
            f64::from_bits((1023u64 - 600) << 52), // 2^-600
        ),
        (1e-300, 1e300),          // div underflow
        (f64::from_bits(1), 2.0), // 2^-1074
        (1e-310, 3.0),
        // out of the mul/div range with a normal result
        (
            f64::from_bits((1023u64 + 600) << 52), // 2^600
            f64::from_bits((1023u64 - 300) << 52), // 2^-300
        ),
        // zeros against huge / tiny
        (0.0, 1e300),
        (-0.0, f64::from_bits(1)),
        (1e300, 0.0),
        // narrowing to f32
        (1e-40, 1.0),
        (f64::from_bits(1), 1.0),
        (1e39, 1.0),
        (
            f32::MAX as f64 * (1.0 + f64::from_bits((1023u64 - 25) << 52)),
            1.0,
        ),
    ];
    const FLT_PAIRS: [(f32, f32); 6] = [
        (1e-38, 1e-38),
        (3e38, 3e38),
        (f32::from_bits(1), 2.0),
        (0.0, 3e38),
        (-0.0, f32::from_bits(1)),
        (3e38, 0.0),
    ];
    const INT32_EDGES: [i32; 2] = [i32::MIN, i32::MAX];

    fn push_state(v: &mut Vec<State>, n: usize, i: usize, cw: u16, fill: impl FnOnce(&mut [u8])) {
        let mut st = v[i % n].clone();
        fill(&mut st.data);
        st.data[0x780..0x782].copy_from_slice(&cw.to_le_bytes());
        v.push(st);
    }

    let n = v.len();
    if n == 0 {
        return;
    }
    let to_finite_f32 = |a: f64| -> f32 {
        if a == 0.0 {
            a as f32
        } else if a.abs() > f32::MAX as f64 {
            a.signum() as f32 * 3e38
        } else if a.abs() < f32::from_bits(1) as f64 {
            a.signum() as f32 * f32::from_bits(1)
        } else {
            a as f32
        }
    };

    if src.contains("fildl 0x10(%rbx)") {
        let mut i = 0;
        for cw in CWS {
            for val in INT32_EDGES {
                push_state(v, n, i, cw, |d| {
                    d[0x10..0x14].copy_from_slice(&val.to_le_bytes());
                });
                i += 1;
            }
        }
    } else if src.contains("flds 0x10(%rbx)") && !src.contains("fldl 0x18(%rbx)") {
        let mut i = 0;
        for cw in CWS {
            for (a, b) in FLT_PAIRS {
                push_state(v, n, i, cw, |d| {
                    d[0x10..0x14].copy_from_slice(&a.to_le_bytes());
                    d[0x14..0x18].copy_from_slice(&b.to_le_bytes());
                });
                i += 1;
            }
        }
    } else if src.contains("flds 0x10(%rbx)") && src.contains("fldl 0x18(%rbx)") {
        for (i, (a, b)) in DBL_PAIRS
            .into_iter()
            .map(|(a, b)| (to_finite_f32(a), b))
            .chain(std::iter::once((1e-38_f32, 1e-300_f64)))
            .enumerate()
        {
            push_state(v, n, i, CWS[i & 1], |d| {
                d[0x10..0x14].copy_from_slice(&a.to_le_bytes());
                d[0x18..0x20].copy_from_slice(&b.to_le_bytes());
            });
        }
    } else {
        let second_f32 = src.contains("fcoms 0x18(%rbx)");
        for (i, (a, b)) in DBL_PAIRS.into_iter().enumerate() {
            push_state(v, n, i, CWS[i & 1], |d| {
                d[0x10..0x18].copy_from_slice(&a.to_le_bytes());
                if second_f32 {
                    d[0x18..0x1c].copy_from_slice(&to_finite_f32(b).to_le_bytes());
                } else {
                    d[0x18..0x20].copy_from_slice(&b.to_le_bytes());
                }
            });
        }
    }
}

/// The form's cases: the same random starting states (seeded by the form) every time, the
/// producers in turn.
fn cases(form: usize) -> Vec<State> {
    static PRODUCED: std::sync::OnceLock<Vec<Vec<u8>>> = std::sync::OnceLock::new();
    let producers = PRODUCED.get_or_init(|| {
        producers()
            .iter()
            .map(|p| if p.is_empty() { Vec::new() } else { code_of(p) })
            .collect()
    });
    let mut rng = Rng(0x6d75_7461_7465 ^ ((form as u64 + 1) * 0x9e37_79b9));
    let mut cs: Vec<State> = (0..states())
        .map(|k| {
            let mut data: Vec<u8> = (0..0x1000).map(|_| rng.u64() as u8).collect();
            // floating-point edge values in memory too (the vector and x87 memory forms)
            if rng.below(2) == 0 {
                for q in data.as_chunks_mut::<8>().0 {
                    let v = if rng.below(2) == 0 {
                        *rng.pick(&F64_EDGES)
                    } else {
                        (*rng.pick(&F32_EDGES) as u64) << 32 | *rng.pick(&F32_EDGES) as u64
                    };
                    *q = v.to_le_bytes();
                }
            }
            // the x87 forms' control word (`fldcw 0x380(%rdi)`: RDI = data + 0x400): every
            // precision and rounding control, and unmasked exceptions now and then
            let cw = *rng.pick(&[
                0x27f, 0x37f, 0x7f, 0x67f, 0xa7f, 0xe7f, 0x37e, 0x35f, 0x373u16,
            ]);
            data[0x780..0x782].copy_from_slice(&cw.to_le_bytes());
            // Direct3D 9's x87 control word (24-bit precision) for the forms that load it, and
            // MXCSR with each rounding control in turn (from the state's number: the random
            // stream, and so every other form's states, stays as it was)
            data[0x788..0x78a].copy_from_slice(&0x007fu16.to_le_bytes());
            let cw32 = [0x27fu16, 0x26f, 0x277, 0x7f][k as usize & 3];
            data[0x78c..0x78e].copy_from_slice(&cw32.to_le_bytes());
            let mx = 0x1f80u32 | (k as u32 & 3) << 13;
            data[0x790..0x794].copy_from_slice(&mx.to_le_bytes());
            // and an MXCSR with flags (any of the six) for `ldmxcsr 0x394(%rdi)`
            let mxf = 0x1f80u32 | ((k as u32 * 7) & 0x3f) | ((k as u32 >> 2) & 3) << 13;
            data[0x794..0x798].copy_from_slice(&mxf.to_le_bytes());
            // and MXCSR's flush controls for `ldmxcsr 0x398(%rdi)`
            let mxz = 0x1f80u32 | [0, 0x8040][k as usize & 1] | ((k as u32 >> 1) & 3) << 13;
            data[0x798..0x79c].copy_from_slice(&mxz.to_le_bytes());
            // and four RCP/RSQRT operands for `0x3a0(%rdi)`, each lane a special or boundary
            // value in turn: zeros, denormals, infinities, NaNs, negatives,
            // the reciprocal's denormal boundary 2^126, the smallest normal, normals
            const RCP_EDGES: [u32; 16] = [
                0x0000_0000,
                0x8000_0001,
                0x7f80_0000,
                0xff80_0000,
                0x7fa0_0001,
                0xffc0_0000,
                0xbf80_0000,
                0x7e80_0000,
                0x7e80_0001,
                0x7f00_0000,
                0x0080_0000,
                0x3f80_0000,
                0x4049_0fdb,
                0x8000_0000,
                0x0000_0001,
                0x7f7f_ffff,
            ];
            for lane in 0..4 {
                let v = RCP_EDGES[(k as usize * 5 + lane * 3) % RCP_EDGES.len()];
                data[0x7a0 + 4 * lane..0x7a4 + 4 * lane].copy_from_slice(&v.to_le_bytes());
            }
            let mut snap = testkit::random_snap(&mut rng, data.len() as u64);
            // the producer's operands: edge values often (a zero, equal or extreme result is
            // where the flag paths differ)
            for r in [14, 15] {
                snap.gpr[r] = match rng.below(6) {
                    0 => 0,
                    1 => u64::MAX,
                    2 => snap.gpr[29 - r],
                    3 => 1 << rng.below(64),
                    _ => snap.gpr[r],
                };
            }
            // floating-point edge values in whole registers (NaN against NaN, infinity against
            // infinity: the slow paths of the vector forms), as floats or as doubles
            for x in snap.xmm.iter_mut() {
                match rng.below(3) {
                    0 => {}
                    1 => {
                        for half in x.iter_mut() {
                            let (lo, hi) = (*rng.pick(&F32_EDGES), *rng.pick(&F32_EDGES));
                            *half = (hi as u64) << 32 | lo as u64;
                        }
                    }
                    _ => *x = [*rng.pick(&F64_EDGES), *rng.pick(&F64_EDGES)],
                }
            }
            State {
                snap,
                data,
                producer: producers[k as usize % producers.len()].clone(),
            }
        })
        .collect();
    if FORMS[form].0.contains("fnsave") {
        append_x87_directed(FORMS[form].0, &mut cs);
    }
    cs
}

/// An emulator kept across a form's states (its translation of the form is reused), and
/// whether it ran anything yet.
struct Kept(Emulator, bool);

fn kept(mode: Mode, form: usize) -> Kept {
    Kept(Emulator::with_config(mode, cfg_of(form)), false)
}

/// The forms that run with `Config::int_fast` (the engine's default; the
/// divisions whose rare paths are out of line).
const INTFAST: &[&str] = &[
    "xor %edx,%edx; divl %ecx",
    "mov %ebx,%eax; cltd; idivl %ecx",
    "cqto; idivq %rcx",
    "or $1,%ecx; mov %ecx,%edx; shr $1,%edx; divl %ecx",
    "mov %ecx,%edx; sar $3,%edx; idivl %ecx",
    "or $1,%rcx; mov %rcx,%rdx; shr $1,%rdx; divq 0x10(%rbx)",
];

/// The forms that run with `Config::zero_idiom` (the engine's default).
const ZEROIDIOM: &[&str] = &[
    "xor %al,%al; cmp %r8,%r9",
    "sub %ah,%ah; cmp %r8,%r9",
    "xor %r9w,%r9w; cmp %r8,%r10",
    "sub %edx,%edx",
    "xor %r12,%r12; cmp %r8,%r9",
    "pxor %xmm3,%xmm3",
];

/// The forms that run with `Config::narrow_fast` (the engine's default;
/// partial_reg_8_16).
const NARROW: &[&str] = &[
    "or $5,%al; cmp %r8,%r9",
    "and $0xf0,%ah; cmp %r8,%r9",
    "xor $0x1234,%cx; cmp %r8,%r9",
    "add $3,%bh; cmp %r8,%r9",
    "add $0xff,%ch; cmp %r8,%r9",
    "add %ah,%al; cmp %r8,%r9",
    "sub %dh,%cl; cmp %r8,%r9",
    "and %al,%dh; cmp %r8,%r9",
    "or %dh,%ch; cmp %r8,%r9",
    "add %ah,%ah; cmp %r8,%r9",
    "incb %al; cmp %r8,%r9",
    "decb %bh; cmp %r8,%r9",
    "negw %dx; cmp %r8,%r9",
    "notb %ah",
    "mov %ah,%cl",
    "movb $0,%dh",
    "movsbw %ah,%dx",
];

/// A survivor of a lazy-flags kind write (`MOVZ FOP, #kind | size << 8`) under the forced
/// NZCV-CARRIER: a block that ends right after the producer leaves through
/// carrier_known, which reads only FRES, FS1 and FS2, and its exit writes FOP = NZCV_OP, so the
/// kind is dead there; a fault, helper or dynamic consumer later in a longer block still reads it.
/// A producer's kind only (MATERIALIZED, ADD..SBB): never the carrier's own NZCV_OP, which its
/// exits and entry saves leave for the next reader.
fn carrier_dead_fop(f: &[&str]) -> bool {
    let forced = std::env::var("VMMATE_X86_LEVERS_FORCE")
        .is_ok_and(|v| v.split(',').any(|l| l.trim() == "nzcv_carrier"));
    let word = f
        .get(4)
        .and_then(|w| u32::from_str_radix(w.trim_start_matches("0x"), 16).ok());
    let kind = |w: u32| (w >> 5) as u64 & 0xff;
    forced
        && vmmate_x86::jit::has_flagm()
        && word.is_some_and(|w| {
            w & 0xffe0_001f == 0xd280_000d
                && (kind(w) == vmmate_x86::flags::MATERIALIZED
                    || (vmmate_x86::flags::ADD..=vmmate_x86::flags::SBB).contains(&kind(w)))
        })
}

/// The engine's flag levers (vmmate-xtajit `config_from_env`, each on unless its switch says
/// 0), which the forced NZCV-CARRIER runs with: the carrier ships with them, so its
/// mutants are measured on the code that ships, not on `Config::default`'s flag paths.
const SHIPPED_FLAGS: &str = "flaginl,flags_nzcv,flags2,statemap,carrier_rec,rmw_pend,fault_flags,\
     all,nzcv_jcc,flagx,narrow,shld_fast,fscope,intfast,zeroidiom";

/// The forms that run with `Config::nzcv_carrier` (the engine's default).
const CARRIER: &[&str] = &[
    "cmovs 0x40(%rbx),%rax; cmovc 0x48(%rbx),%rdx; lock cmpxchg16b 0x40(%rbx); setz %r11b",
    "cmovs 0x40(%rbx),%rax; cmovc 0x48(%rbx),%rdx; cmpxchg16b 0x40(%rbx)",
    "add %rcx,%rax; fldl 0x10(%rbx); adc %rdx,%r8; fnsave 0x300(%rdi)",
    "add %rcx,%rax; fldl 0x10(%rbx); fldl 0x18(%rbx); fcomi %st(1),%st; setb %dl; fnsave 0x300(%rdi)",
    "add %rcx,%rax; fnclex; adc %rdx,%r8; fnsave 0x300(%rdi)",
];

/// A form's configuration: the default, with `Config::int_fast` for [`INTFAST`]'s,
/// `Config::zero_idiom` for [`ZEROIDIOM`]'s, `Config::narrow_fast` for [`NARROW`]'s and
/// `Config::nzcv_carrier` for [`CARRIER`]'s; under the forced NZCV-CARRIER, [`SHIPPED_FLAGS`]
/// on top.
fn cfg_of(form: usize) -> Config {
    let carrier = std::env::var("VMMATE_X86_LEVERS_FORCE")
        .is_ok_and(|v| v.split(',').any(|l| l.trim() == "nzcv_carrier"));
    let base = if carrier {
        Config::default()
            .with_levers(SHIPPED_FLAGS)
            .expect("shipped flag levers")
    } else {
        Config::default()
    };
    Config {
        int_fast: base.int_fast || INTFAST.contains(&FORMS[form].0),
        zero_idiom: base.zero_idiom || ZEROIDIOM.contains(&FORMS[form].0),
        narrow_fast: base.narrow_fast || NARROW.contains(&FORMS[form].0),
        nzcv_carrier: base.nzcv_carrier || CARRIER.contains(&FORMS[form].0),
        ..base
    }
}

/// Run one state in `emu` (made for `mode` with the form's configuration, [`cfg_of`]).
fn run(emu: &mut Kept, form: usize, code: &[u8], st: &State, mode: Mode) -> Res {
    let case = Case {
        name: FORMS[form].0,
        code,
        data: &st.data,
        snap: st.snap,
        flag_mask: FORMS[form].1,
    };
    let fresh = !std::mem::replace(&mut emu.1, true);
    testkit::run_emulated_on(&mut emu.0, fresh, &case, mode, cfg_of(form), |c| {
        if !st.producer.is_empty() {
            let i = vmmate_x86::decode::decode_mode(&st.producer, c.rip, false).unwrap();
            // SAFETY: the producers touch registers only.
            unsafe { vmmate_x86::interp::exec(c, &i) }.unwrap();
        }
    })
}

fn jit(form: usize) -> Kept {
    kept(Mode::Jit, form)
}

/// The mutants of a form: (word index among the breakable ones + 1, operator), applicable ones
/// only.
fn mutants(words: &[(u32, u32)]) -> Vec<(u32, u32)> {
    let mut v = Vec::new();
    for (k, &(_, w)) in words.iter().enumerate() {
        for op in 0..4 {
            if mutate_word(w, op).is_some() {
                v.push((k as u32 + 1, op));
            }
        }
    }
    v
}

/// A mutant child that crashes exits with a code (128 + the signal) instead of dying by the
/// signal: no ReportCrash run per crashed child (2026-10-31: several forms' children at once
/// started 5+ ReportCrashService instances). Installed before the emulator's own SIGBUS/SIGSEGV
/// handlers (jit/fault.rs), which chain to it for faults they do not handle. The parent counts
/// either way of ending as the mutant detected.
fn exit_on_crash() {
    extern "C" fn on_crash(sig: libc::c_int) {
        // SAFETY: _exit is async-signal-safe.
        unsafe { libc::_exit(128 + sig) };
    }
    for sig in [
        libc::SIGSEGV,
        libc::SIGBUS,
        libc::SIGILL,
        libc::SIGTRAP,
        libc::SIGFPE,
        libc::SIGABRT,
        libc::SIGSYS,
    ] {
        // SAFETY: installing a handler that only calls _exit, in this child process.
        unsafe {
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = on_crash as *const () as usize;
            sa.sa_flags = libc::SA_ONSTACK;
            libc::sigaction(sig, &sa, std::ptr::null_mut());
        }
    }
}

/// The child: run the form's mutants from `from` on, a line per mutant before and after.
#[test]
fn mutant_child() {
    let (Ok(form), Ok(from)) = (
        std::env::var("VMMATE_X86_MUTANT_FORM"),
        std::env::var("VMMATE_X86_MUTANT_FROM"),
    ) else {
        return;
    };
    let (form, from): (usize, usize) = (form.parse().unwrap(), from.parse().unwrap());
    // a mutant may crash this child (counted as detected): no macOS crash report per mutant
    testkit::quiet_crash_reports();
    exit_on_crash();
    let _l = testkit::lock();
    let code = code_of(FORMS[form].0);
    let cs = cases(form);
    let mut interp = kept(Mode::Interp, form);
    let oracle: Vec<Res> = cs
        .iter()
        .map(|st| run(&mut interp, form, &code, st, Mode::Interp))
        .collect();
    let nth = (FORMS[form].2 as u64) << 40;
    // interpreter helper calls: a mutant that agrees with the interpreter but calls it more
    // often has broken a fast path into its fallback (a slowdown, not a wrong result)
    HELPER_PROFILE.store(true, Ordering::SeqCst);
    let helpers = || helper_profile().iter().map(|e| e.1).sum::<u64>();
    MUTATE.store(MUTATE_MEASURE | nth, Ordering::SeqCst);
    MUTATE_RECORDS.store(0, Ordering::SeqCst);
    let mut emu = jit(form);
    let h0 = helpers();
    for st in &cs {
        let _ = run(&mut emu, form, &code, st, Mode::Jit);
    }
    let base = helpers() - h0;
    assert_eq!(
        MUTATE_RECORDS.load(Ordering::SeqCst),
        1,
        "{}: the form must be one translation (fp traps {}, daz steps {})",
        FORMS[form].0,
        vmmate_x86::jit::fault::FP_TRAPS.load(Ordering::SeqCst),
        vmmate_x86::jit::DAZ_STEPS.load(Ordering::SeqCst)
    );
    // after each mutant: the unbroken translation still agrees with the interpreter from the
    // first states (a broken store may have written anywhere in this process: the emulator,
    // the expected results, the allocator; what it hit would be blamed on later mutants)
    let sentinel = || {
        MUTATE.store(MUTATE_MEASURE | nth, Ordering::SeqCst);
        let mut emu = jit(form);
        cs.iter().zip(&oracle).take(16).all(|(st, o)| {
            let mut e = run(&mut emu, form, &code, st, Mode::Jit);
            x87_mxcsr(form, o, &mut e);
            same(o, &e, FORMS[form].1)
        })
    };
    let words = MUTATE_WORDS.lock().unwrap().clone();
    let ms = mutants(&words);
    if std::env::var_os("VMMATE_X86_MUTANT_DUMP").is_some() {
        // the words as `.inst` lines for a disassembler (a relocated word, which is not
        // broken, as `b .`), each with its index among the breakable ones
        let (lo, hi) = (words[0].0, words[words.len() - 1].0);
        for at in lo..=hi {
            match words.iter().position(|w| w.0 == at) {
                Some(k) => println!(".inst {:#010x} // {k}", words[k].1),
                None => println!(".inst 0x14000000 // relocated"),
            }
        }
        return;
    }
    let mut out = std::io::stdout();
    writeln!(out, "\nmutants {}", ms.len()).unwrap();
    for (n, &(w, op)) in ms.iter().enumerate().skip(from) {
        writeln!(out, "try {n}").unwrap();
        out.flush().unwrap();
        MUTATE.store(w as u64 | (op as u64) << 32 | nth, Ordering::SeqCst);
        // a fresh emulator: the mutant translated once, then run from every state
        let mut emu = jit(form);
        let h0 = helpers();
        let killed = cs.iter().zip(&oracle).any(|(st, o)| {
            let mut e = run(&mut emu, form, &code, st, Mode::Jit);
            x87_mxcsr(form, o, &mut e);
            !same(o, &e, FORMS[form].1)
        });
        let slowed = !killed && helpers() - h0 > base;
        let word = words[w as usize - 1].1;
        writeln!(
            out,
            "{} {n} word {} {word:#010x} op {op}",
            if killed {
                "killed"
            } else if slowed {
                "slowed"
            } else {
                "survived"
            },
            w - 1
        )
        .unwrap();
        if !sentinel() {
            // this process is no longer to be trusted: start again after this mutant
            writeln!(out, "restart {n}").unwrap();
            out.flush().unwrap();
            return;
        }
        out.flush().unwrap();
    }
    MUTATE.store(0, Ordering::SeqCst);
    writeln!(out, "done").unwrap();
}

/// Run the form's mutants in children: the mutant count, the ones only slower, survivor descriptions.
/// From mutant `from` on, children stalled `stall_s` seconds without output are killed. With `alone`
/// (no other form's children run beside it) such a stall counts as the mutant detected (a broken
/// translation that spins); otherwise it is inconclusive (a slow surviving mutant on a loaded host
/// looks the same) and the run stops there: the last field is the mutant to rerun alone from.
struct FormRun {
    total: Option<usize>,
    slowed: usize,
    survivors: Vec<String>,
    stalled: Option<usize>,
}

fn mutate_form(form: usize, from: usize, stall_s: u64, alone: bool) -> FormRun {
    let exe = std::env::current_exe().unwrap();
    let codes = codes_env(form);
    let mut from = from;
    let (mut total, mut survivors, mut slowed) = (None, Vec::new(), 0);
    let log = std::env::temp_dir().join(format!("vmmate-mutant-{}-{form}.out", std::process::id()));
    loop {
        // output to a file the parent watches: a child that stops making progress is killed
        let mut stalled = false;
        let mut child = std::process::Command::new(&exe)
            .args(["--exact", "mutant_child", "--nocapture", "--test-threads=1"])
            .env("VMMATE_X86_MUTANT_FORM", form.to_string())
            .env("VMMATE_X86_MUTANT_FROM", from.to_string())
            .env("VMMATE_X86_MUTANT_CODE", &codes)
            .stdout(std::fs::File::create(&log).unwrap())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let (mut size, mut since) = (0, std::time::Instant::now());
        let status = loop {
            if let Some(st) = child.try_wait().unwrap() {
                break st;
            }
            let now = std::fs::metadata(&log).map(|m| m.len()).unwrap_or(0);
            if now != size {
                (size, since) = (now, std::time::Instant::now());
            } else if since.elapsed() > std::time::Duration::from_secs(stall_s) {
                // (our own child)
                stalled = true;
                let _ = child.kill();
                break child.wait().unwrap();
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        };
        let mut stderr = String::new();
        if let Some(mut e) = child.stderr.take() {
            use std::io::Read;
            let _ = e.read_to_string(&mut stderr);
        }
        let text = std::fs::read_to_string(&log).unwrap_or_default();
        let mut tried = None;
        let mut done = false;
        for l in text.lines() {
            let f: Vec<&str> = l.split_whitespace().collect();
            match f.first() {
                Some(&"mutants") => total = f[1].parse().ok(),
                Some(&"try") => tried = f[1].parse::<usize>().ok(),
                Some(&"killed") => tried = None,
                Some(&"slowed") => {
                    tried = None;
                    slowed += 1;
                }
                Some(&"survived") => {
                    if !carrier_dead_fop(&f) {
                        survivors.push(l.to_string());
                    }
                    tried = None;
                }
                Some(&"done") => done = true,
                // the sentinel failed after the last mutant reported
                Some(&"restart") => tried = f.get(1).and_then(|v| v.parse().ok()),
                _ => {}
            }
        }
        if done {
            break;
        }
        if stalled && !alone {
            // inconclusive under load: rerun from this mutant (or from where this child began)
            let _ = std::fs::remove_file(&log);
            return FormRun {
                total,
                slowed,
                survivors,
                stalled: Some(tried.unwrap_or(from)),
            };
        }
        // the mutant that crashed the child (or hung it, running alone) counts as detected; go
        // on after it
        let n = tried.unwrap_or_else(|| {
            panic!(
                "{}: the child stopped outside a mutant: {status}\n{stderr}",
                FORMS[form].0
            )
        });
        from = n + 1;
    }
    let _ = std::fs::remove_file(&log);
    FormRun {
        total,
        slowed,
        survivors,
        stalled: None,
    }
}

/// Seconds without output after which a mutant child is taken to hang: under parallel load (the
/// stall is then only rerun alone) and alone (a stall then counts as the mutant detected).
const STALL_S: u64 = 20;
const STALL_ALONE_S: u64 = 60;

#[test]
fn instruction_forms_match_the_interpreter_and_their_mutants_do_not() {
    if std::env::var_os("VMMATE_X86_MUTANT_FORM").is_some() {
        return;
    }
    let list = std::env::var_os("VMMATE_X86_MUTATION_SURVIVORS").is_some();
    let mut bad = Vec::new();
    let (mut all, mut slower, mut lived) = (0, 0, 0);
    let mut checked = Vec::new();
    for (form, &(src, mask, nth, _)) in FORMS.iter().enumerate() {
        // the check: the translation agrees with the interpreter from every state (form by form
        // in this process: the emulator's mutation hook is process-wide)
        {
            let _l = testkit::lock();
            let code = code_of(src);
            MUTATE.store(MUTATE_MEASURE | (nth as u64) << 40, Ordering::SeqCst);
            MUTATE_WORDS.lock().unwrap().clear();
            let (mut ie, mut je) = (kept(Mode::Interp, form), jit(form));
            for (k, st) in cases(form).iter().enumerate() {
                let (i, mut j) = (
                    run(&mut ie, form, &code, st, Mode::Interp),
                    run(&mut je, form, &code, st, Mode::Jit),
                );
                x87_mxcsr(form, &i, &mut j);
                if !same(&i, &j, mask) {
                    let d = match (&i, &j) {
                        (Ok(x), Ok(y)) => testkit::diff(x, y, mask),
                        _ => format!(
                            "  interpreter {:?}, jit {:?}",
                            i.as_ref().err(),
                            j.as_ref().err()
                        ),
                    };
                    bad.push(format!(
                        "{src}: state {k} (producer {:?}), interpreter vs jit:\n{d}",
                        producers()[k % producers().len()]
                    ));
                    break;
                }
            }
            MUTATE.store(0, Ordering::SeqCst);
            if MUTATE_WORDS.lock().unwrap().is_empty() {
                bad.push(format!("{src}: no host words recorded (not translated?)"));
                continue;
            }
        }
        checked.push(form);
    }
    // The mutants: each form's run in its own child processes (mutate_form), several forms at a
    // time. A child's outcome is the same whatever runs beside it (FORMS); one form after another
    // took 510 s of check.sh's debug test gate (2026-10-31). VMMATE_X86_MUTATION_JOBS=<n> (default 2:
    // check.sh runs this beside other test binaries, on a host other lanes share).
    let jobs = std::env::var("VMMATE_X86_MUTATION_JOBS")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(2)
        .clamp(1, checked.len().max(1));
    let next = std::sync::atomic::AtomicUsize::new(0);
    let done = std::sync::Mutex::new(Vec::new());
    std::thread::scope(|sc| {
        for _ in 0..jobs {
            sc.spawn(|| {
                while let Some(&form) = checked.get(next.fetch_add(1, Ordering::SeqCst)) {
                    let r = mutate_form(form, 0, STALL_S, jobs == 1);
                    done.lock().unwrap().push((form, r));
                }
            });
        }
    });
    let mut done = done.into_inner().unwrap();
    done.sort_by_key(|d| d.0);
    // A stall beside other forms' children proves nothing (a slow survivor looks the same): those
    // forms go on from the stalled mutant one at a time, where a stall (STALL_ALONE_S) is a hang.
    let mut rerun = 0;
    for (form, r) in done.iter_mut() {
        if let Some(from) = r.stalled.take() {
            rerun += 1;
            let more = mutate_form(*form, from, STALL_ALONE_S, true);
            r.total = r.total.or(more.total);
            r.slowed += more.slowed;
            r.survivors.extend(more.survivors);
        }
    }
    if rerun > 0 {
        eprintln!("mutation: {rerun} forms stalled under load, rerun alone from the stall");
    }
    for (form, r) in done {
        let (n, slow, surv) = (r.total.unwrap_or(0), r.slowed, r.survivors);
        let (src, _, _, allowed) = FORMS[form];
        all += n;
        slower += slow;
        lived += surv.len();
        if n == 0 || surv.len() > allowed {
            bad.push(format!(
                "{src}: {} of {n} mutants survive (allowed {allowed}):\n  {}",
                surv.len(),
                surv.join("\n  ")
            ));
        } else if list && !surv.is_empty() {
            eprintln!(
                "{src}: {} of {n} survive:\n  {}",
                surv.len(),
                surv.join("\n  ")
            );
        }
    }
    eprintln!(
        "mutation: {all} mutants over {} forms: {} wrong, {slower} only slower, {lived} survive",
        FORMS.len(),
        all - slower - lived
    );
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

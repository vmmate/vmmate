//! NANPROBE: what Apple's x86-64 compatibility mode (the thread state
//! [`super::enable_hw_tso`] enters; Apple FP mode, ACTLR_EL1 bit 5) does to the float operations
//! generated code relies on for NaNs: FMAX/FMIN/FMAXNM/FMINNM (scalar, vector, the FMAXV/FMAXP
//! reductions of the NaN screens and the x87 guard), NaN propagation of FADD/FMUL/FDIV, default NaN
//! generation, FCVT between widths, FCMP and FPSR. [`report`] runs every case on the calling
//! thread (in the mode) and on a fresh thread (plain AArch64: the mode is per thread, not
//! inherited) and prints the cases that differ, and for arithmetic whether the mode's result is
//! x86's (SSE: the first source's NaN quieted, else the second's; the negative default NaN).

use std::arch::asm;

const DN: u64 = 1 << 25;

/// One case's result: the result bits and FPSR (or NZCV for compares) after it.
type Res = (u64, u64);

macro_rules! bin_d {
    ($ins:literal) => {
        |a: u64, b: u64| -> Res {
            let (r, f): (u64, u64);
            // SAFETY: register-only float arithmetic; FPSR is this thread's and cleared first.
            unsafe {
                asm!("msr fpsr, xzr", "fmov {x:d}, {a}", "fmov {y:d}, {b}",
                     concat!($ins, " {z:d}, {x:d}, {y:d}"), "fmov {r}, {z:d}", "mrs {f}, fpsr",
                     a = in(reg) a, b = in(reg) b, r = out(reg) r, f = out(reg) f,
                     x = out(vreg) _, y = out(vreg) _, z = out(vreg) _, options(nostack));
            }
            (r, f)
        }
    };
}
macro_rules! bin_s {
    ($ins:literal) => {
        |a: u64, b: u64| -> Res {
            let (r, f): (u64, u64);
            // SAFETY: as bin_d.
            unsafe {
                asm!("msr fpsr, xzr", "fmov {x:s}, {a:w}", "fmov {y:s}, {b:w}",
                     concat!($ins, " {z:s}, {x:s}, {y:s}"), "fmov {r:w}, {z:s}", "mrs {f}, fpsr",
                     a = in(reg) a, b = in(reg) b, r = out(reg) r, f = out(reg) f,
                     x = out(vreg) _, y = out(vreg) _, z = out(vreg) _, options(nostack));
            }
            (r, f)
        }
    };
}
macro_rules! bin_2d {
    ($ins:literal) => {
        |a: u64, b: u64| -> Res {
            let (r, f): (u64, u64);
            // SAFETY: as bin_d.
            unsafe {
                asm!("msr fpsr, xzr", "dup {x:v}.2d, {a}", "dup {y:v}.2d, {b}",
                     concat!($ins, " {z:v}.2d, {x:v}.2d, {y:v}.2d"), "umov {r}, {z:v}.d[0]", "mrs {f}, fpsr",
                     a = in(reg) a, b = in(reg) b, r = out(reg) r, f = out(reg) f,
                     x = out(vreg) _, y = out(vreg) _, z = out(vreg) _, options(nostack));
            }
            (r, f)
        }
    };
}
macro_rules! bin_4s {
    ($ins:literal) => {
        |a: u64, b: u64| -> Res {
            let (r, f): (u64, u64);
            // SAFETY: as bin_d.
            unsafe {
                asm!("msr fpsr, xzr", "dup {x:v}.4s, {a:w}", "dup {y:v}.4s, {b:w}",
                     concat!($ins, " {z:v}.4s, {x:v}.4s, {y:v}.4s"), "umov {r:w}, {z:v}.s[0]", "mrs {f}, fpsr",
                     a = in(reg) a, b = in(reg) b, r = out(reg) r, f = out(reg) f,
                     x = out(vreg) _, y = out(vreg) _, z = out(vreg) _, options(nostack));
            }
            (r, f)
        }
    };
}
/// Pairwise/across reductions: lane 0 = a, lane 1 = b (2D), lanes 0, 2 = a and 1, 3 = b (4S).
macro_rules! red_2d {
    ($ins:literal) => {
        |a: u64, b: u64| -> Res {
            let (r, f): (u64, u64);
            // SAFETY: as bin_d.
            unsafe {
                asm!("msr fpsr, xzr", "fmov {x:d}, {a}", "ins {x:v}.d[1], {b}",
                     concat!($ins, " {z:d}, {x:v}.2d"), "fmov {r}, {z:d}", "mrs {f}, fpsr",
                     a = in(reg) a, b = in(reg) b, r = out(reg) r, f = out(reg) f,
                     x = out(vreg) _, z = out(vreg) _, options(nostack));
            }
            (r, f)
        }
    };
}
macro_rules! red_4s {
    ($ins:literal) => {
        |a: u64, b: u64| -> Res {
            let (r, f): (u64, u64);
            // SAFETY: as bin_d.
            unsafe {
                asm!("msr fpsr, xzr", "dup {x:v}.4s, {a:w}", "ins {x:v}.s[1], {b:w}", "ins {x:v}.s[3], {b:w}",
                     concat!($ins, " {z:s}, {x:v}.4s"), "fmov {r:w}, {z:s}", "mrs {f}, fpsr",
                     a = in(reg) a, b = in(reg) b, r = out(reg) r, f = out(reg) f,
                     x = out(vreg) _, z = out(vreg) _, options(nostack));
            }
            (r, f)
        }
    };
}
macro_rules! un {
    ($pre:literal, $ins:literal, $post:literal) => {
        |a: u64, _b: u64| -> Res {
            let (r, f): (u64, u64);
            // SAFETY: as bin_d.
            unsafe {
                asm!("msr fpsr, xzr", $pre, $ins, $post, "mrs {f}, fpsr",
                     a = in(reg) a, r = out(reg) r, f = out(reg) f,
                     x = out(vreg) _, z = out(vreg) _, options(nostack));
            }
            (r, f)
        }
    };
}
macro_rules! cmp {
    ($pre:literal, $ins:literal) => {
        |a: u64, b: u64| -> Res {
            let (r, f): (u64, u64);
            // SAFETY: as bin_d; NZCV is clobbered (declared by not passing preserves_flags).
            unsafe {
                asm!("msr fpsr, xzr", $pre, $ins, "mrs {r}, nzcv", "mrs {f}, fpsr",
                     a = in(reg) a, b = in(reg) b, r = out(reg) r, f = out(reg) f,
                     x = out(vreg) _, y = out(vreg) _, options(nostack));
            }
            (r, f)
        }
    };
}

fn fpcr() -> u64 {
    let v: u64;
    // SAFETY: reads this thread's FPCR.
    unsafe { asm!("mrs {}, fpcr", out(reg) v, options(nostack, nomem)) };
    v
}

fn set_fpcr(v: u64) {
    // SAFETY: this thread's FPCR; only DN is changed by the callers and restored after.
    unsafe { asm!("msr fpcr, {}", in(reg) v, options(nostack, nomem)) };
}

/// Double and single operands: QNaNs and SNaNs with payloads, a negative QNaN, ±0, 1, ±inf, -1.
const D: [(&str, u64); 10] = [
    ("qa", 0x7ff8_0000_0000_0001),
    ("qb", 0x7ff8_0000_0000_0002),
    ("sa", 0x7ff0_0000_0000_0003),
    ("sb", 0x7ff0_0000_0000_0004),
    ("nq", 0xfff8_0000_0000_0005),
    ("+0", 0),
    ("-0", 1 << 63),
    ("1", 0x3ff0_0000_0000_0000),
    ("inf", 0x7ff0_0000_0000_0000),
    ("-1", 0xbff0_0000_0000_0000),
];
const S: [(&str, u64); 10] = [
    ("qa", 0x7fc0_0001),
    ("qb", 0x7fc0_0002),
    ("sa", 0x7f80_0003),
    ("sb", 0x7f80_0004),
    ("nq", 0xffc0_0005),
    ("+0", 0),
    ("-0", 0x8000_0000),
    ("1", 0x3f80_0000),
    ("inf", 0x7f80_0000),
    ("-1", 0xbf80_0000),
];

fn nan(dbl: bool, v: u64) -> bool {
    if dbl {
        v & !(1 << 63) > 0x7ff0_0000_0000_0000
    } else {
        v & 0x7fff_ffff > 0x7f80_0000
    }
}

fn quiet(dbl: bool, v: u64) -> u64 {
    if dbl { v | 1 << 51 } else { v | 1 << 22 }
}

/// x86 SSE's result for a NaN case of ADD/MUL/DIV with `a` the first source: None when neither is
/// a NaN (and the operation is not invalid: those are listed with `Some(indefinite)`).
fn x86(dbl: bool, op: &str, a: u64, b: u64) -> Option<u64> {
    if nan(dbl, a) {
        return Some(quiet(dbl, a));
    }
    if nan(dbl, b) {
        return Some(quiet(dbl, b));
    }
    let (inf, z) = if dbl {
        (0x7ff0_0000_0000_0000u64, 0u64)
    } else {
        (0x7f80_0000, 0)
    };
    let mag = |v: u64| if dbl { v & !(1 << 63) } else { v & 0x7fff_ffff };
    let invalid = match op {
        "fmul" => (mag(a) == inf && mag(b) == z) || (mag(a) == z && mag(b) == inf),
        "fdiv" => (mag(a) == z && mag(b) == z) || (mag(a) == inf && mag(b) == inf),
        "fadd" => mag(a) == inf && mag(b) == inf && (a ^ b) >> if dbl { 63 } else { 31 } & 1 == 1,
        "fsub" => mag(a) == inf && mag(b) == inf && (a ^ b) >> if dbl { 63 } else { 31 } & 1 == 0,
        "fsqrt" => a >> if dbl { 63 } else { 31 } & 1 == 1 && mag(a) != z,
        _ => false,
    };
    invalid.then_some(if dbl {
        0xfff8_0000_0000_0000
    } else {
        0xffc0_0000
    })
}

type Case = (&'static str, bool, bool, fn(u64, u64) -> Res);

fn cases() -> Vec<Case> {
    // (name, double, binary, function)
    vec![
        ("fmax d", true, true, bin_d!("fmax")),
        ("fmin d", true, true, bin_d!("fmin")),
        ("fmaxnm d", true, true, bin_d!("fmaxnm")),
        ("fminnm d", true, true, bin_d!("fminnm")),
        ("fmax s", false, true, bin_s!("fmax")),
        ("fmin s", false, true, bin_s!("fmin")),
        ("fmaxnm s", false, true, bin_s!("fmaxnm")),
        ("fminnm s", false, true, bin_s!("fminnm")),
        ("fmax 2d", true, true, bin_2d!("fmax")),
        ("fmin 2d", true, true, bin_2d!("fmin")),
        ("fmaxnm 2d", true, true, bin_2d!("fmaxnm")),
        ("fminnm 2d", true, true, bin_2d!("fminnm")),
        ("fmax 4s", false, true, bin_4s!("fmax")),
        ("fmin 4s", false, true, bin_4s!("fmin")),
        ("fmaxnm 4s", false, true, bin_4s!("fmaxnm")),
        ("fminnm 4s", false, true, bin_4s!("fminnm")),
        ("fmaxp 2d", true, true, red_2d!("fmaxp")),
        ("fminp 2d", true, true, red_2d!("fminp")),
        ("fmaxnmp 2d", true, true, red_2d!("fmaxnmp")),
        ("fmaxv 4s", false, true, red_4s!("fmaxv")),
        ("fminv 4s", false, true, red_4s!("fminv")),
        ("fmaxnmv 4s", false, true, red_4s!("fmaxnmv")),
        // (the screens' NaN tests and magnitudes, x87-nanfix: FCMEQ v, v and FABS)
        ("fcmeq d", true, true, bin_d!("fcmeq")),
        ("fcmeq s", false, true, bin_s!("fcmeq")),
        ("fcmeq 2d", true, true, bin_2d!("fcmeq")),
        ("fcmeq 4s", false, true, bin_4s!("fcmeq")),
        (
            "fabs d",
            true,
            false,
            un!("fmov {x:d}, {a}", "fabs {z:d}, {x:d}", "fmov {r}, {z:d}"),
        ),
        (
            "fabs s",
            false,
            false,
            un!(
                "fmov {x:s}, {a:w}",
                "fabs {z:s}, {x:s}",
                "fmov {r:w}, {z:s}"
            ),
        ),
        ("fadd d", true, true, bin_d!("fadd")),
        ("fsub d", true, true, bin_d!("fsub")),
        ("fmul d", true, true, bin_d!("fmul")),
        ("fdiv d", true, true, bin_d!("fdiv")),
        ("fadd s", false, true, bin_s!("fadd")),
        ("fsub s", false, true, bin_s!("fsub")),
        ("fmul s", false, true, bin_s!("fmul")),
        ("fdiv s", false, true, bin_s!("fdiv")),
        ("fadd 2d", true, true, bin_2d!("fadd")),
        ("fsub 2d", true, true, bin_2d!("fsub")),
        ("fmul 2d", true, true, bin_2d!("fmul")),
        ("fdiv 2d", true, true, bin_2d!("fdiv")),
        ("fadd 4s", false, true, bin_4s!("fadd")),
        ("fsub 4s", false, true, bin_4s!("fsub")),
        ("fmul 4s", false, true, bin_4s!("fmul")),
        ("fdiv 4s", false, true, bin_4s!("fdiv")),
        (
            "fsqrt d",
            true,
            false,
            un!("fmov {x:d}, {a}", "fsqrt {z:d}, {x:d}", "fmov {r}, {z:d}"),
        ),
        (
            "fsqrt s",
            false,
            false,
            un!(
                "fmov {x:s}, {a:w}",
                "fsqrt {z:s}, {x:s}",
                "fmov {r:w}, {z:s}"
            ),
        ),
        (
            "fsqrt 2d",
            true,
            false,
            un!(
                "dup {x:v}.2d, {a}",
                "fsqrt {z:v}.2d, {x:v}.2d",
                "umov {r}, {z:v}.d[1]"
            ),
        ),
        (
            "fsqrt 4s",
            false,
            false,
            un!(
                "dup {x:v}.4s, {a:w}",
                "fsqrt {z:v}.4s, {x:v}.4s",
                "umov {r:w}, {z:v}.s[3]"
            ),
        ),
        (
            "fcvt s<-d",
            true,
            false,
            un!("fmov {x:d}, {a}", "fcvt {z:s}, {x:d}", "fmov {r:w}, {z:s}"),
        ),
        (
            "fcvt d<-s",
            false,
            false,
            un!("fmov {x:s}, {a:w}", "fcvt {z:d}, {x:s}", "fmov {r}, {z:d}"),
        ),
        (
            "fcvtn 2s<-2d",
            true,
            false,
            un!(
                "dup {x:v}.2d, {a}",
                "fcvtn {z:v}.2s, {x:v}.2d",
                "umov {r:w}, {z:v}.s[0]"
            ),
        ),
        (
            "fcvtl 2d<-2s",
            false,
            false,
            un!(
                "dup {x:v}.4s, {a:w}",
                "fcvtl {z:v}.2d, {x:v}.2s",
                "umov {r}, {z:v}.d[0]"
            ),
        ),
        (
            "fcmp d",
            true,
            true,
            cmp!("fmov {x:d}, {a}\nfmov {y:d}, {b}", "fcmp {x:d}, {y:d}"),
        ),
        (
            "fcmpe d",
            true,
            true,
            cmp!("fmov {x:d}, {a}\nfmov {y:d}, {b}", "fcmpe {x:d}, {y:d}"),
        ),
        (
            "fcmp s",
            false,
            true,
            cmp!("fmov {x:s}, {a:w}\nfmov {y:s}, {b:w}", "fcmp {x:s}, {y:s}"),
        ),
        ("fcmeq 2d", true, true, bin_2d!("fcmeq")),
        ("fcmgt 2d", true, true, bin_2d!("fcmgt")),
        ("fcmge 4s", false, true, bin_4s!("fcmge")),
    ]
}

/// Every case under FPCR.DN = 0 and 1 (the rest of FPCR as the thread has it): one line each,
/// `name dn a b -> result fpsr`.
pub fn table() -> Vec<String> {
    let old = fpcr();
    let mut out = Vec::new();
    for dn in [0, DN] {
        set_fpcr(old & !DN | dn);
        for (name, dbl, binary, f) in cases() {
            let vals = if dbl { &D } else { &S };
            for (an, a) in vals {
                let bs: &[(&str, u64)] = if binary { vals } else { &vals[..1] };
                for (bn, b) in bs {
                    let (r, fl) = f(*a, *b);
                    out.push(format!(
                        "{name} dn{} {an} {} -> {r:#x} fpsr {fl:#x}",
                        u8::from(dn != 0),
                        if binary { bn } else { "-" }
                    ));
                }
            }
        }
    }
    set_fpcr(old);
    out
}

/// `VMMATE_X86_NANPROBE=1`: print the cases where this thread (just switched to the x86-64
/// compatibility mode) and a fresh plain thread differ, then for ADD/SUB/MUL/DIV/SQRT whether
/// this thread's NaN results are x86's. Returns (cases, differing, x86 mismatches in the mode).
pub fn report(tag: &str) -> (usize, usize, usize) {
    let here = table();
    let plain = std::thread::spawn(table).join().unwrap_or_default();
    fn fz(tag: &str, t: &str) {
        let r: f64;
        let (a, b) = (
            std::hint::black_box(1e-310f64),
            std::hint::black_box(2f64.powi(60)),
        );
        // SAFETY: FZ alone, restored before the block ends.
        unsafe {
            asm!("mrs {o}, fpcr", "orr {w}, {o}, #0x1000000", "msr fpcr, {w}",
                 "fmul {r:d}, {a:d}, {b:d}", "msr fpcr, {o}",
                 o = out(reg) _, w = out(reg) _, r = lateout(vreg) r, a = in(vreg) a, b = in(vreg) b,
                 options(nostack));
        }
        eprintln!(
            "vmmate-x86: nanprobe {tag} {t}: fpcr {:#x} FZ flushes {}",
            fpcr(),
            r == 0.0
        );
    }
    fz(tag, "this thread");
    let t = tag.to_string();
    let _ = std::thread::spawn(move || fz(&t, "plain thread")).join();
    let mut diff = 0;
    for (h, p) in here.iter().zip(&plain) {
        if h != p {
            diff += 1;
            eprintln!("vmmate-x86: nanprobe {tag} DIFF mode [{h}] plain [{p}]");
        }
    }
    let mut bad = 0;
    let mut i = 0;
    for dn in [false, true] {
        for (name, dbl, binary, _) in cases() {
            let vals = if dbl { &D } else { &S };
            let nb = if binary { vals.len() } else { 1 };
            for (_, a) in vals {
                for (_, b) in &vals[..nb] {
                    let line = &here[i];
                    i += 1;
                    let op = name.split(' ').next().unwrap_or("");
                    if !matches!(op, "fadd" | "fsub" | "fmul" | "fdiv" | "fsqrt") {
                        continue;
                    }
                    let Some(want) = x86(dbl, op, *a, if binary { *b } else { 0 }) else {
                        continue;
                    };
                    let got = line
                        .split(" -> ")
                        .nth(1)
                        .and_then(|s| s.split(' ').next())
                        .and_then(|s| u64::from_str_radix(s.trim_start_matches("0x"), 16).ok());
                    if got != Some(want) {
                        bad += 1;
                        eprintln!(
                            "vmmate-x86: nanprobe {tag} NOT-X86 dn{} [{line}] x86 {want:#x}",
                            u8::from(dn)
                        );
                    }
                }
            }
        }
    }
    eprintln!(
        "vmmate-x86: nanprobe {tag} done: {} cases, {diff} differ between this thread and a plain one, {bad} NaN results here not x86's",
        here.len()
    );
    (here.len(), diff, bad)
}

#[cfg(test)]
mod tests {
    /// On a plain thread (cargo test cannot enter the compatibility mode) the probe runs, both
    /// threads agree, and AArch64's NaN rules are not x86's (an SNaN second operand wins, the
    /// default NaN is positive), so the probe can report a mismatch.
    #[test]
    fn nanprobe_plain_threads_agree_and_are_not_x86() {
        let (n, diff, bad) = super::report("test");
        assert!(n > 1000, "{n} cases");
        assert_eq!(diff, 0, "two plain threads differ");
        assert!(bad > 0, "plain AArch64 reported as x86");
    }
}

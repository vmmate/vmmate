// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-crt/LICENSE)
//! vmmate_crt::math against Wine's ucrtbase.dll and msvcrt.dll (see oracle/mod.rs for the
//! switches): every served answer must equal Wine's bits with errno 0, every export a DLL lacks
//! must be declined on that face, and every decline is counted by its reason.

#[allow(dead_code, reason = "oracle/mod.rs helpers other families use")]
mod oracle;

use oracle::{Diffs, Rng, iters, oracle};
use vmmate_crt::math as m;

type D1 = fn(f64, bool) -> Option<f64>;
type D2 = fn(f64, f64, bool) -> Option<f64>;
type S1 = fn(f32, bool) -> Option<f32>;
type S2 = fn(f32, f32, bool) -> Option<f32>;

enum MathFn {
    D1(D1),
    D2(D2),
    S1(S1),
    S2(S2),
}

/// Arguments the generator sends to every function, besides the per-function thresholds.
const SPECIAL: &[f64] = &[
    0.0,
    -0.0,
    1.0,
    -1.0,
    0.5,
    -0.5,
    2.0,
    -2.0,
    f64::INFINITY,
    f64::NEG_INFINITY,
    f64::MAX,
    f64::MIN_POSITIVE,
    1e22,
    9007199254740992.0,
    2147483648.0,
    -2147483648.0,
];

/// A bit pattern in the function's width: random bits, uniform in +-scale, a log-uniform
/// magnitude, near 1, below 1e-300 (f32: 1e-38), subnormal, near a multiple of pi/4 (small and
/// huge multiples), |x| in 1e5..1e300 (f32: 1e5..1e38), a few ulps from a threshold, a special
/// value, an integer or half-integer, or a NaN with a random payload (quiet or signalling, either
/// sign).
fn arg(r: &mut Rng, scale: f64, near: &[f64], wide: bool) -> u64 {
    let unit = |r: &mut Rng| (r.next() >> 11) as f64 / (1u64 << 53) as f64;
    let sign = |r: &mut Rng| if r.below(2) == 0 { 1.0 } else { -1.0 };
    let bits = |v: f64| {
        if wide {
            v.to_bits()
        } else {
            u64::from((v as f32).to_bits())
        }
    };
    let nudge = |r: &mut Rng, b: u64| {
        let d = r.below(17) as i64 - 8;
        if wide {
            b.wrapping_add_signed(d)
        } else {
            u64::from((b as u32).wrapping_add_signed(d as i32))
        }
    };
    let (exp_bits, man_bits) = if wide { (11, 52) } else { (8, 23) };
    let top = 1u64 << (exp_bits + man_bits);
    match r.below(26) {
        0..=3 => {
            if wide {
                r.next()
            } else {
                r.next() & 0xffff_ffff
            }
        }
        4..=6 => bits((2.0 * unit(r) - 1.0) * scale),
        7..=8 => bits(sign(r) * 10f64.powf(23.0 * unit(r) - 20.0)),
        9..=10 => bits(1.0 + 0.4 * (unit(r) - 0.5)),
        11 => {
            let (hi, lo) = if wide { (300.0, 323.0) } else { (38.0, 45.0) };
            bits(sign(r) * 10f64.powf(-hi - (lo - hi) * unit(r)))
        }
        12 => (r.next() & ((1u64 << man_bits) - 1)) | (r.below(2) * top),
        13..=14 => {
            let k = if r.below(4) == 0 {
                (r.next() >> r.below(64)) as f64
            } else {
                r.below(1 << 20) as f64
            };
            let v = sign(r) * k * std::f64::consts::FRAC_PI_4;
            nudge(r, bits(v))
        }
        15 => {
            let e = if wide { 295.0 } else { 33.0 };
            bits(sign(r) * 10f64.powf(5.0 + e * unit(r)))
        }
        16..=18 if !near.is_empty() => {
            let v = *r.pick(near);
            nudge(r, bits(v))
        }
        16..=19 => bits(*r.pick(SPECIAL)),
        20 => bits(r.below(201) as f64 - 100.0),
        21 => bits(r.below(201) as f64 - 100.0 + 0.5),
        22 => {
            let payload = (r.next() & ((1u64 << (man_bits - 1)) - 1)) | 1;
            let quiet = r.below(2) << (man_bits - 1);
            (r.below(2) * top) | (((1u64 << exp_bits) - 1) << man_bits) | payload | quiet
        }
        _ => bits(sign(r) * unit(r) * 4.0),
    }
}

/// pow's second argument: an integer (small, or up to and past 2^53), a half-integer, 0, an
/// infinity, or one that puts y*log2(x) near the overflow and underflow edges; None keeps the
/// generic one.
fn pow_y(r: &mut Rng, x: f64, wide: bool) -> Option<f64> {
    Some(match r.below(8) {
        0 => r.below(81) as f64 - 40.0,
        1 => (r.next() >> (11 + r.below(40))) as f64,
        2 => r.below(81) as f64 - 40.0 + 0.5,
        3 => *r.pick(&[0.0, -0.0, f64::INFINITY, f64::NEG_INFINITY, 1.0, -1.0, 0.5]),
        4 => {
            let l = x.abs().log2();
            if l == 0.0 || !l.is_finite() {
                return None;
            }
            let edges: &[f64] = if wide {
                &[1024.0, -1022.0, -1074.0, -1075.0]
            } else {
                &[128.0, -126.0, -149.0, -150.0]
            };
            *r.pick(edges) / l * (1.0 + (r.below(9) as f64 - 4.0) * 1e-15)
        }
        _ => return None,
    })
}

fn nan64(b: u64) -> bool {
    f64::from_bits(b).is_nan()
}

fn nan32(b: u64) -> bool {
    f32::from_bits(b as u32).is_nan()
}

/// The math functions against both of Wine's DLLs, ucrtbase.dll ('u', `ucrt` true) and
/// msvcrt.dll ('m', `ucrt` false).
#[test]
fn math_family() {
    use MathFn::*;
    let Some(mut o) = oracle("math_family") else {
        return;
    };
    let exp_t: &[f64] = &[
        709.782712893384,
        709.7827128933841,
        -708.3964185322641,
        -745.1332191019411,
        -745.1332191019412,
        1e-300,
    ];
    let expf_t: &[f64] = &[88.72283, 88.72284, -87.33654, -103.97208, -103.27893, 0.0];
    let exp2_t: &[f64] = &[1024.0, -1022.0, -1074.0, -1075.0, 512.0];
    let exp2f_t: &[f64] = &[128.0, -126.0, -149.0, -150.0];
    let log_t: &[f64] = &[1.0, 0.0, f64::MIN_POSITIVE, 0.9375, 1.0625, 2.0];
    let trig_t: &[f64] = &[
        1647099.3291652855,
        1e5,
        3.0e8,
        std::f64::consts::FRAC_PI_2,
        std::f64::consts::FRAC_PI_4,
        2.356194490192345,
        1e-9,
    ];
    let inv_t: &[f64] = &[1.0, -1.0, 0.5, 0.975, 1e-9, 1.0000000000000002];
    let hyp_t: &[f64] = &[
        710.4758600739439,
        709.782712893384,
        22.0,
        0.5493061443340548,
        1e-8,
        89.41599,
        88.7228,
        9.0,
    ];
    let pow_t: &[f64] = &[2.0, 10.0, 0.5, 1.0000001, 0.9999999, -2.0, -1.0, 1e-310];
    let round_t: &[f64] = &[
        0.5,
        1.5,
        2.5,
        -0.5,
        -2.5,
        4503599627370496.0,
        4503599627370497.0,
        8388608.0,
        0.49999999999999994,
    ];
    let fns: &[(&str, MathFn, f64, &[f64])] = &[
        ("exp", D1(m::exp), 800.0, exp_t),
        ("exp2", D1(m::exp2), 1100.0, exp2_t),
        ("log", D1(m::log), 1e6, log_t),
        ("log2", D1(m::log2), 1e6, log_t),
        ("log10", D1(m::log10), 1e6, log_t),
        ("pow", D2(m::pow), 20.0, pow_t),
        ("sin", D1(m::sin), 1e7, trig_t),
        ("cos", D1(m::cos), 1e7, trig_t),
        ("tan", D1(m::tan), 1e7, trig_t),
        ("asin", D1(m::asin), 1.1, inv_t),
        ("acos", D1(m::acos), 1.1, inv_t),
        ("atan", D1(m::atan), 100.0, inv_t),
        ("atan2", D2(m::atan2), 100.0, inv_t),
        ("sinh", D1(m::sinh), 800.0, hyp_t),
        ("cosh", D1(m::cosh), 800.0, hyp_t),
        ("tanh", D1(m::tanh), 30.0, hyp_t),
        ("cbrt", D1(m::cbrt), 1e6, log_t),
        ("_hypot", D2(m::hypot), 1e6, log_t),
        ("hypot", D2(m::hypot), 1e6, log_t),
        ("fmod", D2(m::fmod), 1e6, pow_t),
        ("sqrt", D1(m::sqrt), 1e6, log_t),
        ("floor", D1(m::floor), 1e17, round_t),
        ("ceil", D1(m::ceil), 1e17, round_t),
        ("trunc", D1(m::trunc), 1e17, round_t),
        ("round", D1(m::round), 1e17, round_t),
        ("expf", S1(m::expf), 100.0, expf_t),
        ("exp2f", S1(m::exp2f), 160.0, exp2f_t),
        ("logf", S1(m::logf), 1e6, log_t),
        ("log2f", S1(m::log2f), 1e6, log_t),
        ("log10f", S1(m::log10f), 1e6, log_t),
        ("powf", S2(m::powf), 20.0, pow_t),
        ("sinf", S1(m::sinf), 1e7, trig_t),
        ("cosf", S1(m::cosf), 1e7, trig_t),
        ("tanf", S1(m::tanf), 1e7, trig_t),
        ("asinf", S1(m::asinf), 1.1, inv_t),
        ("acosf", S1(m::acosf), 1.1, inv_t),
        ("atanf", S1(m::atanf), 100.0, inv_t),
        ("atan2f", S2(m::atan2f), 100.0, inv_t),
        ("sinhf", S1(m::sinhf), 100.0, hyp_t),
        ("coshf", S1(m::coshf), 100.0, hyp_t),
        ("tanhf", S1(m::tanhf), 12.0, hyp_t),
        ("cbrtf", S1(m::cbrtf), 1e6, log_t),
        ("_hypotf", S2(m::hypotf), 1e6, log_t),
        ("fmodf", S2(m::fmodf), 1e6, pow_t),
        ("sqrtf", S1(m::sqrtf), 1e6, log_t),
        ("floorf", S1(m::floorf), 1e8, round_t),
        ("ceilf", S1(m::ceilf), 1e8, round_t),
        ("truncf", S1(m::truncf), 1e8, round_t),
        ("roundf", S1(m::roundf), 1e8, round_t),
    ];
    let mut r = Rng::new(7);
    let mut d = Diffs::default();
    let i686 = oracle::arch() == "i686" && oracle::have_faces();
    let per = (iters() / 10).max(200);
    let mut cases = 0;
    for (export, f, scale, near) in fns {
        let wide = matches!(f, D1(_) | D2(_));
        for dll in ['u', 'm'] {
            let ucrt = dll == 'u';
            for _ in 0..per {
                let a = arg(&mut r, *scale, near, wide);
                let mut b = arg(&mut r, *scale, near, wide);
                if export.starts_with("pow") {
                    let x = if wide {
                        f64::from_bits(a)
                    } else {
                        f64::from(f32::from_bits(a as u32))
                    };
                    if let Some(y) = pow_y(&mut r, x, wide) {
                        b = if wide {
                            y.to_bits()
                        } else {
                            u64::from((y as f32).to_bits())
                        };
                    }
                }
                let (line, ours, nan) = match f {
                    D1(f) => (
                        format!("m1 {dll} {export} {a:x}"),
                        f(f64::from_bits(a), ucrt).map(|v| format!("{:016x}", v.to_bits())),
                        nan64(a),
                    ),
                    D2(f) => (
                        format!("m2 {dll} {export} {a:x} {b:x}"),
                        f(f64::from_bits(a), f64::from_bits(b), ucrt)
                            .map(|v| format!("{:016x}", v.to_bits())),
                        nan64(a) || nan64(b),
                    ),
                    S1(f) => (
                        format!("f1 {dll} {export} {a:x}"),
                        f(f32::from_bits(a as u32), ucrt).map(|v| format!("{:08x}", v.to_bits())),
                        nan32(a),
                    ),
                    S2(f) => (
                        format!("f2 {dll} {export} {a:x} {b:x}"),
                        f(f32::from_bits(a as u32), f32::from_bits(b as u32), ucrt)
                            .map(|v| format!("{:08x}", v.to_bits())),
                        nan32(a) || nan32(b),
                    ),
                };
                let wine = o.ask(&line);
                cases += 1;
                // i686 oracle: Wine's i386 copy computes on x87; vmmate's i686 face must still give
                // the host's answers (Wine x86_64's musl), and a decline Wine's
                if i686 && wine != "ERR nofn" {
                    let face = o.ask(&line.replacen(
                        &format!(" {dll} "),
                        &format!(" {} ", dll.to_ascii_uppercase()),
                        1,
                    ));
                    let want = match &ours {
                        Some(v) if oracle::crt2_on() => format!("{v} 0"),
                        _ => wine.clone(),
                    };
                    if face != want {
                        d.add(format!("{line} [face]: want {want} face {face}"));
                    }
                    if let Some(v) = &ours
                        && wine != format!("{v} 0")
                    {
                        d.known("wine i386 x87 math differs from Wine x86_64 (the face on keeps x86_64's answer)");
                        continue;
                    }
                }
                if wine == "ERR nofn" && *export == "hypot" {
                    d.known("not exported: msvcrt.dll has _hypot only");
                    continue;
                }
                if wine == "ERR nofn" && i686 {
                    let face = o.ask(&line.replacen(
                        &format!(" {dll} "),
                        &format!(" {} ", dll.to_ascii_uppercase()),
                        1,
                    ));
                    if face == wine {
                        d.known("not exported on i386 by Wine or the face (-arch=!i386)");
                    } else {
                        d.add(format!("{line} [face]: Wine lacks the export, face {face}"));
                    }
                    continue;
                }
                if wine == "ERR nofn" {
                    match ours {
                        Some(ours) => d.add(format!("{line}: Wine lacks the export, ours {ours}")),
                        None => d.known("not exported (declined)"),
                    }
                    continue;
                }
                let Some(ours) = ours else {
                    if !wine.ends_with(" 0") {
                        d.known("declined: Wine sets errno");
                    } else if nan {
                        d.known("declined: NaN argument");
                    } else if export.starts_with("exp") || export.starts_with("pow") {
                        let v = u64::from_str_radix(&wine[..wine.len() - 2], 16).unwrap_or(1);
                        let (tiny, mag) = if wide {
                            (1u64 << 52, v << 1 >> 1)
                        } else {
                            (1 << 23, v & 0x7fff_ffff)
                        };
                        if mag < tiny {
                            d.known("declined: math_error(_UNDERFLOW), no errno");
                        } else {
                            d.known("declined: other");
                            println!("DECLINED {line}: wine {wine}");
                        }
                    } else if export.starts_with("fmod") && b & !(1 << 63) & !(1 << 31) == 0 {
                        d.known("declined: fmod(x, 0), host default NaN");
                    } else {
                        d.known("declined: other");
                        println!("DECLINED {line}: wine {wine}");
                    }
                    continue;
                };
                if wine != format!("{ours} 0") {
                    println!("MISMATCH {line}: wine {wine} ours {ours}");
                    d.add(format!("{line}: wine {wine} ours {ours}"));
                }
            }
        }
    }
    d.finish("math_family", cases);
}

/// vmmate's DLLs (`VMMATE_CRT2=1`) against Wine's, end to end through each math export (served
/// answers, and declines that reach the face's Wine copy).
#[test]
fn math_faces() {
    if !oracle::have_faces() {
        println!("SKIP wine_oracle_math math_faces: VMMATE_ORACLE_DLLS not set");
        return;
    }
    let Some(mut o) = oracle("math_faces") else {
        return;
    };
    let d1 = [
        "sin", "cos", "tan", "asin", "acos", "atan", "exp", "log", "log10", "sinh", "cosh", "tanh",
        "floor", "ceil", "sqrt", "exp2", "log2", "cbrt", "trunc", "round",
    ];
    let d2 = ["atan2", "pow", "fmod", "_hypot", "hypot"];
    let mut r = Rng::new(11);
    let mut d = Diffs::default();
    let per = (iters() / 100).max(20);
    let mut cases = 0;
    let scales = [1.1, 20.0, 800.0, 1e7, 1e17];
    for (kind, names) in [("1", &d1[..]), ("2", &d2[..])] {
        for name in names {
            for wide in [true, false] {
                let export = if wide {
                    name.to_string()
                } else if *name == "hypot" {
                    continue;
                } else {
                    format!("{name}f")
                };
                for (w, face) in [('u', 'U'), ('m', 'M')] {
                    for _ in 0..per {
                        let scale = *r.pick(&scales);
                        let a = arg(&mut r, scale, &[1.0, 0.5, 2.0], wide);
                        let b = arg(&mut r, scale, &[1.0, 0.5, 2.0], wide);
                        let cmd = if wide { 'm' } else { 'f' };
                        let line = if kind == "1" {
                            format!("{cmd}{kind} {{}} {export} {a:x}")
                        } else {
                            format!("{cmd}{kind} {{}} {export} {a:x} {b:x}")
                        };
                        let x = o.ask(&line.replace("{}", &w.to_string()));
                        let y = o.ask(&line.replace("{}", &face.to_string()));
                        cases += 1;
                        if x != y && oracle::arch() == "i686" {
                            d.known("wine i386 x87 math (the face is checked against the host in math_family)");
                        } else if x != y {
                            d.add(format!("{line} [{w}]: wine {x} ours {y}"));
                        }
                    }
                }
            }
        }
    }
    d.finish("math_faces", cases);
}

// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-crt/LICENSE)
//! Golden answers per architecture, Wine's Windows-verified math tables
//! (dlls/ucrtbase/tests/misc.c `test_math_errors`, `test_exp`, `test_expf`; dlls/msvcrt/tests/misc.c
//! `test_math_functions`) and a panic sweep over raw bit patterns.
//!
//! GOLDEN was generated from Wine 11's libs/musl compiled with clang -O2 -fno-builtin
//! -ffp-contract=off for x86_64 (Wine's x86_64 build) and equals Linux Wine 9.0's
//! ucrtbase.dll/msvcrt.dll (tests/wine_oracle_math.rs). Its rows include the arguments where Wine's
//! contracting aarch64 build answers differently, so the aarch64 run of these tests proves that
//! nothing fuses.

#![allow(
    clippy::unreadable_literal,
    clippy::excessive_precision,
    clippy::approx_constant,
    reason = "generated bit patterns and Wine's literals"
)]

use super::*;

fn call(f: &str, a: u64, b: u64) -> Option<u64> {
    let (x, y) = (f64::from_bits(a), f64::from_bits(b));
    let (xf, yf) = (f32::from_bits(a as u32), f32::from_bits(b as u32));
    let d = |r: Option<f64>| r.map(f64::to_bits);
    let s = |r: Option<f32>| r.map(|v| u64::from(v.to_bits()));
    match f {
        "exp" => d(exp(x, true)),
        "exp2" => d(exp2(x, true)),
        "log" => d(log(x, true)),
        "log2" => d(log2(x, true)),
        "log10" => d(log10(x, true)),
        "pow" => d(pow(x, y, true)),
        "sin" => d(sin(x, true)),
        "cos" => d(cos(x, true)),
        "tan" => d(tan(x, true)),
        "asin" => d(asin(x, true)),
        "acos" => d(acos(x, true)),
        "atan" => d(atan(x, true)),
        "atan2" => d(atan2(x, y, true)),
        "sinh" => d(sinh(x, true)),
        "cosh" => d(cosh(x, true)),
        "tanh" => d(tanh(x, true)),
        "cbrt" => d(cbrt(x, true)),
        "hypot" => d(hypot(x, y, true)),
        "fmod" => d(fmod(x, y, true)),
        "sqrt" => d(sqrt(x, true)),
        "floor" => d(floor(x, true)),
        "ceil" => d(ceil(x, true)),
        "trunc" => d(trunc(x, true)),
        "round" => d(round(x, true)),
        "expf" => s(expf(xf, true)),
        "exp2f" => s(exp2f(xf, true)),
        "logf" => s(logf(xf, true)),
        "log2f" => s(log2f(xf, true)),
        "log10f" => s(log10f(xf, true)),
        "powf" => s(powf(xf, yf, true)),
        "sinf" => s(sinf(xf, true)),
        "cosf" => s(cosf(xf, true)),
        "tanf" => s(tanf(xf, true)),
        "asinf" => s(asinf(xf, true)),
        "acosf" => s(acosf(xf, true)),
        "atanf" => s(atanf(xf, true)),
        "atan2f" => s(atan2f(xf, yf, true)),
        "sinhf" => s(sinhf(xf, true)),
        "coshf" => s(coshf(xf, true)),
        "tanhf" => s(tanhf(xf, true)),
        "cbrtf" => s(cbrtf(xf, true)),
        "hypotf" => s(hypotf(xf, yf, true)),
        "fmodf" => s(fmodf(xf, yf, true)),
        "sqrtf" => s(sqrtf(xf, true)),
        "floorf" => s(floorf(xf, true)),
        "ceilf" => s(ceilf(xf, true)),
        "truncf" => s(truncf(xf, true)),
        "roundf" => s(roundf(xf, true)),
        _ => panic!("no function {f}"),
    }
}

const NAMES: [&str; 48] = [
    "exp", "exp2", "log", "log2", "log10", "pow", "sin", "cos", "tan", "asin", "acos", "atan",
    "atan2", "sinh", "cosh", "tanh", "cbrt", "hypot", "fmod", "sqrt", "floor", "ceil", "trunc",
    "round", "expf", "exp2f", "logf", "log2f", "log10f", "powf", "sinf", "cosf", "tanf", "asinf",
    "acosf", "atanf", "atan2f", "sinhf", "coshf", "tanhf", "cbrtf", "hypotf", "fmodf", "sqrtf",
    "floorf", "ceilf", "truncf", "roundf",
];

/// (function, x bits, y bits, Wine x86_64 result bits)
const GOLDEN: &[(&str, u64, u64, u64)] = &[
    ("exp", 0x3ff0000000000000, 0x0, 0x4005bf0a8b145769),
    ("exp", 0xbfe0000000000000, 0x0, 0x3fe368b2fc6f960a),
    ("exp", 0x4085e00000000000, 0x0, 0x7f0d945df4f8ec8e),
    ("exp", 0x3ddb7cdfd9d7bdbb, 0x0, 0x3ff000000006df38),
    ("exp", 0x3fd3333333333333, 0x0, 0x3ff599058c8c1a96),
    ("exp2", 0x3fe0000000000000, 0x0, 0x3ff6a09e667f3bcd),
    ("exp2", 0xc0901a0000000000, 0x0, 0xb504f333f9e),
    ("exp2", 0x408ffc0000000000, 0x0, 0x7fe6a09e667f3bcd),
    ("exp2", 0x400d99999999999a, 0x0, 0x4029fdf8bcce533e),
    ("exp2", 0xbe112e0be826d695, 0x0, 0x3fefffffffa0bc0d),
    ("log", 0x4000000000000000, 0x0, 0x3fe62e42fefa39ef),
    ("log", 0x3ff028f5c28f5c29, 0x0, 0x3f8460d6ccca367c),
    ("log", 0x12688b70e62b, 0x0, 0xc0864e69394d9508),
    ("log", 0x3feff7ced916872b, 0x0, 0xbf5064670d979b73),
    ("log", 0x40c81cd6c8b43958, 0x0, 0x4022d79559791e31),
    ("log2", 0x4008000000000000, 0x0, 0x3ff95c01a39fbd68),
    ("log2", 0x3ff051eb851eb852, 0x0, 0x3f9d413b59703520),
    ("log2", 0x12688b70e62b, 0x0, 0xc0901730dabca5f6),
    ("log2", 0x3fef0a3d70a3d70a, 0x0, 0xbfa67fbe1187ee49),
    ("log2", 0x4202a05f20000000, 0x0, 0x40409c1165ec0627),
    ("log10", 0x4000000000000000, 0x0, 0x3fd34413509f79ff),
    ("log10", 0x12688b70e62b, 0x0, 0xc073600000000000),
    ("log10", 0x405edd2f1a9fbe77, 0x0, 0x4000bb6abfc968ef),
    ("log10", 0x3fe0000000000000, 0x0, 0xbfd34413509f79ff),
    ("sin", 0x3fe0000000000000, 0x0, 0x3fdeaee8744b05f0),
    ("sin", 0x4008000000000000, 0x0, 0x3fc210386db6d55b),
    ("sin", 0x4059000000000000, 0x0, 0xbfe03425b78c4db8),
    ("sin", 0x412e848000000000, 0x0, 0xbfd6664b2568d867),
    ("sin", 0x7e37e43c8800759c, 0x0, 0xbfea2c16b010e385),
    ("sin", 0xc004000000000000, 0x0, 0xbfe326af0dcfcab0),
    ("sin", 0x3e112e0be826d695, 0x0, 0x3e112e0be826d695),
    ("cos", 0x3fe0000000000000, 0x0, 0x3fec1528065b7d50),
    ("cos", 0x4008000000000000, 0x0, 0xbfefae04be85e5d2),
    ("cos", 0x4059000000000000, 0x0, 0x3feb981dbf665fdf),
    ("cos", 0x412e848000000000, 0x0, 0x3fedf9df9906d32c),
    ("cos", 0x7e37e43c8800759c, 0x0, 0xbfe2699022adc4c1),
    ("cos", 0xc004000000000000, 0x0, 0xbfe9a2f7ef858b7d),
    ("tan", 0x3fe0000000000000, 0x0, 0x3fe17b4f5bf3474a),
    ("tan", 0x3ff8000000000000, 0x0, 0x402c33ed50b88777),
    ("tan", 0x4059000000000000, 0x0, 0xbfe2ca74d62b5d38),
    ("tan", 0x412e848000000000, 0x0, 0xbfd7e9768ab734c0),
    ("tan", 0x7e37e43c8800759c, 0x0, 0x3ff6be411f37ac77),
    ("tan", 0xbfe6666666666666, 0x0, 0xbfeaf406c2fc78ae),
    ("asin", 0x3fd3333333333333, 0x0, 0x3fd380159e14f6ff),
    ("asin", 0x3fe6666666666666, 0x0, 0x3fe8d00e692afd95),
    ("asin", 0x3fefae147ae147ae, 0x0, 0x3ff6de3c6f33d51d),
    ("asin", 0xbfe3333333333333, 0x0, 0xbfe4978fa3269ee1),
    ("asin", 0x3ff0000000000000, 0x0, 0x3ff921fb54442d18),
    ("acos", 0x3fd3333333333333, 0x0, 0x3ff441f5ecbeef59),
    ("acos", 0x3fe6666666666666, 0x0, 0x3fe973e83f5d5c9b),
    ("acos", 0x3fefae147ae147ae, 0x0, 0x3fc21df72882bfd8),
    ("acos", 0xbfe3333333333333, 0x0, 0x4001b6e192ebbe44),
    ("acos", 0xbff0000000000000, 0x0, 0x400921fb54442d18),
    ("atan", 0x3fd3333333333333, 0x0, 0x3fd2a73a661eaf06),
    ("atan", 0x3feccccccccccccd, 0x0, 0x3fe77338a80603be),
    ("atan", 0x4000000000000000, 0x0, 0x3ff1b6e192ebbe44),
    ("atan", 0x4024000000000000, 0x0, 0x3ff789bd2c160054),
    ("atan", 0x4415af1d78b58c40, 0x0, 0x3ff921fb54442d18),
    ("atan", 0xbfdccccccccccccd, 0x0, 0xbfdb1009e9ee79bc),
    ("sinh", 0x3fd3333333333333, 0x0, 0x3fd37d42af54b926),
    ("sinh", 0x4000000000000000, 0x0, 0x400d03cf63b6e1a0),
    ("sinh", 0x403e000000000000, 0x0, 0x429370470aec28ed),
    ("sinh", 0x4086300000000000, 0x0, 0x7fe3e21a464507f9),
    ("sinh", 0x3e112e0be826d695, 0x0, 0x3e112e0be826d695),
    ("cosh", 0x3fd3333333333333, 0x0, 0x3ff0b9b4e0b6ec4c),
    ("cosh", 0x4000000000000000, 0x0, 0x400e18fa0df2d9bc),
    ("cosh", 0x403e000000000000, 0x0, 0x429370470aec28ed),
    ("cosh", 0x4086300000000000, 0x0, 0x7fe3e21a464507f9),
    ("tanh", 0x3fd3333333333333, 0x0, 0x3fd2a4dda7d914f9),
    ("tanh", 0x3fe3333333333333, 0x0, 0x3fe12f8292d2ccfc),
    ("tanh", 0x4000000000000000, 0x0, 0x3feed9505e1bc3d4),
    ("tanh", 0x4039000000000000, 0x0, 0x3ff0000000000000),
    ("tanh", 0xbe112e0be826d695, 0x0, 0xbe112e0be826d695),
    ("cbrt", 0x4000000000000000, 0x0, 0x3ff428a2f98d728b),
    ("cbrt", 0x12688b70e62b, 0x0, 0x2a7a9d1b0b5d7427),
    ("cbrt", 0xc03b800000000000, 0x0, 0xc00825b1b6bac03b),
    ("cbrt", 0x7e37e43c8800759c, 0x0, 0x54b249ad2594c37d),
    ("sqrt", 0x4000000000000000, 0x0, 0x3ff6a09e667f3bcd),
    ("sqrt", 0x12688b70e62b, 0x0, 0x1fc1297872d9cbae),
    ("floor", 0xc004000000000000, 0x0, 0xc008000000000000),
    ("floor", 0x4004000000000000, 0x0, 0x4000000000000000),
    ("floor", 0x8000000000000000, 0x0, 0x8000000000000000),
    ("ceil", 0xc004000000000000, 0x0, 0xc000000000000000),
    ("ceil", 0x4004000000000000, 0x0, 0x4008000000000000),
    ("ceil", 0xbfe0000000000000, 0x0, 0x8000000000000000),
    ("trunc", 0xc00599999999999a, 0x0, 0xc000000000000000),
    ("trunc", 0x4376345785d8a000, 0x0, 0x4376345785d8a000),
    ("round", 0x4004000000000000, 0x0, 0x4008000000000000),
    ("round", 0xc004000000000000, 0x0, 0xc008000000000000),
    ("round", 0x3fdfffffffffffff, 0x0, 0x0),
    (
        "pow",
        0x4000000000000000,
        0x3fe0000000000000,
        0x3ff6a09e667f3bcd,
    ),
    (
        "pow",
        0x3ff8000000000000,
        0x4059000000000000,
        0x43969194f299cdda,
    ),
    (
        "pow",
        0xc000000000000000,
        0x4008000000000000,
        0xc020000000000000,
    ),
    (
        "pow",
        0x3feccccccccccccd,
        0xc034800000000000,
        0x40215722fdbc5c39,
    ),
    (
        "pow",
        0x12688b70e62b,
        0x3fe0000000000000,
        0x1fc1297872d9cbae,
    ),
    (
        "atan2",
        0x3ff0000000000000,
        0x4000000000000000,
        0x3fddac670561bb4f,
    ),
    (
        "atan2",
        0xbff0000000000000,
        0xc000000000000000,
        0xc0056c6e7397f5ae,
    ),
    ("atan2", 0x1a56e1fc2f8f359, 0x7e37e43c8800759c, 0x0),
    (
        "atan2",
        0x4008000000000000,
        0xbfe0000000000000,
        0x3ffbc66e44cbc074,
    ),
    (
        "hypot",
        0x4008000000000000,
        0x4010000000000000,
        0x4014000000000000,
    ),
    (
        "hypot",
        0x7e37e43c8800759c,
        0x7e37e43c8800759c,
        0x7e40e4d50f99b211,
    ),
    ("hypot", 0x12688b70e62b, 0x3739a252b281, 0x3a365ff2ea11),
    (
        "hypot",
        0x3ff199999999999a,
        0x400199999999999a,
        0x4003ad69f7f3f386,
    ),
    (
        "fmod",
        0x4025000000000000,
        0x4008000000000000,
        0x3ff8000000000000,
    ),
    (
        "fmod",
        0xc01d000000000000,
        0x4000000000000000,
        0xbff4000000000000,
    ),
    (
        "fmod",
        0x7e37e43c8800759c,
        0x400a666666666666,
        0x3fe60f80f052ca58,
    ),
    ("fmod", 0x1, 0x12688b70e62b, 0x1),
    ("expf", 0x3f800000, 0x0, 0x402df854),
    ("expf", 0xbf000000, 0x0, 0x3f1b4598),
    ("expf", 0x42b00000, 0x0, 0x7ef882b7),
    ("expf", 0xc2ce0000, 0x0, 0x1),
    ("expf", 0x3e99999a, 0x0, 0x3facc82d),
    ("exp2f", 0x3f000000, 0x0, 0x3fb504f3),
    ("exp2f", 0xc3158000, 0x0, 0x1),
    ("exp2f", 0x42ff0000, 0x0, 0x7f3504f3),
    ("exp2f", 0x406ccccd, 0x0, 0x414fefc6),
    ("logf", 0x40000000, 0x0, 0x3f317218),
    ("logf", 0x3f8147ae, 0x0, 0x3c2306ac),
    ("logf", 0x116c2, 0x0, 0xc2b834f2),
    ("logf", 0x3f7fbe77, 0x0, 0xba8322ca),
    ("logf", 0x4640e6b6, 0x0, 0x4116bcab),
    ("log2f", 0x40400000, 0x0, 0x3fcae00d),
    ("log2f", 0x116c2, 0x0, 0xc304e08c),
    ("log2f", 0x3f7851ec, 0x0, 0xbd33fde5),
    ("log10f", 0x40000000, 0x0, 0x3e9a209b),
    ("log10f", 0x116c2, 0x0, 0xc2200001),
    ("log10f", 0x42f6e979, 0x0, 0x4005db56),
    ("sinf", 0x3f000000, 0x0, 0x3ef57744),
    ("sinf", 0x40400000, 0x0, 0x3e1081c3),
    ("sinf", 0x42c80000, 0x0, 0xbf01a12e),
    ("sinf", 0x49742400, 0x0, 0xbeb33259),
    ("sinf", 0x7149f2ca, 0x0, 0xbf4a89b0),
    ("sinf", 0xc0200000, 0x0, 0xbf193578),
    ("cosf", 0x3f000000, 0x0, 0x3f60a940),
    ("cosf", 0x40400000, 0x0, 0xbf7d7026),
    ("cosf", 0x42c80000, 0x0, 0x3f5cc0ee),
    ("cosf", 0x49742400, 0x0, 0x3f6fcefd),
    ("cosf", 0x7149f2ca, 0x0, 0xbf1c9222),
    ("tanf", 0x3f000000, 0x0, 0x3f0bda7b),
    ("tanf", 0x3fc00000, 0x0, 0x41619f6b),
    ("tanf", 0x42c80000, 0x0, 0xbf1653a7),
    ("tanf", 0x49742400, 0x0, 0xbebf4bb5),
    ("tanf", 0x7149f2ca, 0x0, 0x3fa5943b),
    ("asinf", 0x3e99999a, 0x0, 0x3e9c00ad),
    ("asinf", 0x3f333333, 0x0, 0x3f468073),
    ("asinf", 0x3f7d70a4, 0x0, 0x3fb6f1e4),
    ("asinf", 0xbf19999a, 0x0, 0xbf24bc7e),
    ("asinf", 0x3f800000, 0x0, 0x3fc90fdb),
    ("acosf", 0x3e99999a, 0x0, 0x3fa20faf),
    ("acosf", 0x3f333333, 0x0, 0x3f4b9f42),
    ("acosf", 0x3f7d70a4, 0x0, 0x3e10efb5),
    ("acosf", 0xbf19999a, 0x0, 0x400db70d),
    ("acosf", 0xbf800000, 0x0, 0x40490fdb),
    ("atanf", 0x3e99999a, 0x0, 0x3e9539d4),
    ("atanf", 0x3f666666, 0x0, 0x3f3b99c5),
    ("atanf", 0x40000000, 0x0, 0x3f8db70d),
    ("atanf", 0x41200000, 0x0, 0x3fbc4de9),
    ("atanf", 0x60ad78ec, 0x0, 0x3fc90fda),
    ("atanf", 0xbee66666, 0x0, 0xbed8804f),
    ("sinhf", 0x3e99999a, 0x0, 0x3e9bea16),
    ("sinhf", 0x40000000, 0x0, 0x40681e7b),
    ("sinhf", 0x41f00000, 0x0, 0x549b8238),
    ("sinhf", 0x42b20000, 0x0, 0x7f28e166),
    ("coshf", 0x3e99999a, 0x0, 0x3f85cda7),
    ("coshf", 0x40000000, 0x0, 0x4070c7d1),
    ("coshf", 0x41f00000, 0x0, 0x549b8238),
    ("coshf", 0x42b20000, 0x0, 0x7f28e166),
    ("tanhf", 0x3e99999a, 0x0, 0x3e9526ee),
    ("tanhf", 0x3f19999a, 0x0, 0x3f097c14),
    ("tanhf", 0x40000000, 0x0, 0x3f76ca83),
    ("tanhf", 0x41c80000, 0x0, 0x3f800000),
    ("tanhf", 0xb089705f, 0x0, 0xb089705f),
    ("cbrtf", 0x40000000, 0x0, 0x3fa14518),
    ("cbrtf", 0x116c2, 0x0, 0x295109c8),
    ("cbrtf", 0xc1dc0000, 0x0, 0xc0412d8e),
    ("sqrtf", 0x40000000, 0x0, 0x3fb504f3),
    ("sqrtf", 0x116c2, 0x0, 0x1e3ce4e7),
    ("floorf", 0xc0200000, 0x0, 0xc0400000),
    ("floorf", 0x40200000, 0x0, 0x40000000),
    ("floorf", 0x80000000, 0x0, 0x80000000),
    ("ceilf", 0xc0200000, 0x0, 0xc0000000),
    ("ceilf", 0x40200000, 0x0, 0x40400000),
    ("ceilf", 0xbf000000, 0x0, 0x80000000),
    ("truncf", 0xc02ccccd, 0x0, 0xc0000000),
    ("truncf", 0x4cbebc20, 0x0, 0x4cbebc20),
    ("roundf", 0x40200000, 0x0, 0x40400000),
    ("roundf", 0xc0200000, 0x0, 0xc0400000),
    ("powf", 0x40000000, 0x3f000000, 0x3fb504f3),
    ("powf", 0x3fc00000, 0x42c80000, 0x5cb48ca8),
    ("powf", 0xc0000000, 0x40400000, 0xc1000000),
    ("powf", 0x3f666666, 0xc1a40000, 0x410ab91d),
    ("powf", 0x116c2, 0x3f000000, 0x1e3ce4e7),
    ("atan2f", 0x3f800000, 0x40000000, 0x3eed6338),
    ("atan2f", 0xbf800000, 0xc0000000, 0xc02b6374),
    ("atan2f", 0x40400000, 0xbf000000, 0x3fde3372),
    ("hypotf", 0x40400000, 0x40800000, 0x40a00000),
    ("hypotf", 0x7149f2ca, 0x7149f2ca, 0x718ecc90),
    ("hypotf", 0x3f8ccccd, 0x400ccccd, 0x401d6b50),
    ("fmodf", 0x41280000, 0x40400000, 0x3fc00000),
    ("fmodf", 0xc0e80000, 0x40000000, 0xbfa00000),
    ("fmodf", 0x7149f2ca, 0x40533333, 0x402742e4),
    ("sin", 0x408d6e3e2a7cbd78, 0x0, 0xbfe48d6258fe4ac1),
    ("sin", 0xc08aae1156a69ed4, 0x0, 0x3fe5ec4ed21d21ee),
    ("cos", 0x4036ed6305b78540, 0x0, 0xbfe2f904f42e4af6),
    ("cos", 0x4086425ce4f03986, 0x0, 0xbfe5361727f39a09),
    ("tan", 0xc063b8020b24a8a0, 0x0, 0xbfe9625fcb78e8d2),
    ("tan", 0x404d903fc0c8d5c0, 0x0, 0xbfe435e0d9b2ad9e),
    ("asin", 0x3fd76bad5204f1b4, 0x0, 0x3fd7fa45252ef20e),
    ("asin", 0x3fe4163d7d8cff90, 0x0, 0x3fe5b735259d623f),
    ("acos", 0x3feb6b294c44766a, 0x0, 0x3fe155a42b0312e2),
    ("acos", 0xbfe11977ccef692c, 0x0, 0x4001138c8a952cc8),
    ("atan", 0x4004febaae7fb8ec, 0x0, 0x3ff34ecd41c4bbde),
    ("atan", 0x3fc59c97b2c8ef40, 0x0, 0x3fc568e68faa59ea),
    (
        "atan2",
        0xc0012f68664ec55a,
        0x4021bd94035e85a0,
        0xbfce69a93c291b6a,
    ),
    (
        "atan2",
        0x40056344c4bb3064,
        0xbfec7f6edbc77330,
        0x3ffe470b000a6ea4,
    ),
    ("cosh", 0xc03095d3dca45781, 0x0, 0x415e6e617b7a6a64),
    ("asinf", 0x3ef65d80, 0x0, 0x3f008340),
    ("asinf", 0x3f1ce654, 0x0, 0x3f28e2e7),
    ("acosf", 0x3efcc4cc, 0x0, 0x3f86f8de),
    ("acosf", 0x3f4a9e0c, 0x0, 0x3f28571d),
    ("atanf", 0x3ed5e80e, 0x0, 0x3eca9f08),
    ("atanf", 0x3ece3fe2, 0x0, 0x3ec41152),
    ("tanhf", 0xbf106c0e, 0x0, 0xbf02d41e),
    ("tanhf", 0xbe23760f, 0x0, 0xbe221635),
    ("sinhf", 0x40d4b415, 0x0, 0x43c09d1c),
    ("log10f", 0x41cd5b54, 0x0, 0x3fb467d8),
    ("atan2f", 0xc0a1f616, 0x40e64f4b, 0xbf1ce67e),
    ("atan2f", 0x3f004a61, 0x3f9bf8e1, 0x3ec7c52e),
];

/// Arguments where Wine reports through math_error or errno: always declined.
const DECLINED: &[(&str, u64, u64)] = &[
    ("exp", 0xc087200000000000, 0x0),
    ("pow", 0x4024000000000000, 0xc073400000000000),
];

#[test]
fn golden_per_architecture() {
    let mut bad = Vec::new();
    for &(f, a, b, want) in GOLDEN {
        let got = call(f, a, b);
        if got != Some(want) {
            bad.push(format!("{f}({a:#x}, {b:#x}): want {want:#x} got {got:x?}"));
        }
    }
    for &(f, a, b) in DECLINED {
        if let Some(v) = call(f, a, b) {
            bad.push(format!(
                "{f}({a:#x}, {b:#x}): want a decline, served {v:#x}"
            ));
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

/// `test_math_errors`: every row where Windows sets errno or calls `_matherr` must be declined; the
/// others are served.
#[test]
fn wine_math_errors_table() {
    let inf = f64::INFINITY;
    let one: &[(&str, f64, bool)] = &[
        ("acos", -inf, true),
        ("acos", -2.0, true),
        ("acos", -1.0, false),
        ("acos", 1.0, false),
        ("acos", 2.0, true),
        ("acos", inf, true),
        ("asin", -inf, true),
        ("asin", -2.0, true),
        ("asin", -1.0, false),
        ("asin", 1.0, false),
        ("asin", 2.0, true),
        ("asin", inf, true),
        ("atan", -inf, false),
        ("atan", 0.0, false),
        ("atan", inf, false),
        ("cos", -inf, true),
        ("cos", inf, true),
        ("cosh", -inf, false),
        ("cosh", 0.0, false),
        ("cosh", inf, false),
        ("exp", -inf, false),
        ("exp", -1e100, true),
        ("exp", 1e100, true),
        ("exp", inf, false),
        ("exp2", -inf, false),
        ("exp2", -1e100, false),
        ("exp2", 1e100, true),
        ("exp2", inf, false),
        ("log", -inf, true),
        ("log", -1.0, true),
        ("log", 0.0, true),
        ("log", inf, false),
        ("log10", -inf, true),
        ("log10", -1.0, true),
        ("log10", 0.0, true),
        ("log10", inf, false),
        ("log2", inf, false),
        ("sin", -inf, true),
        ("sin", inf, true),
        ("sinh", -inf, false),
        ("sinh", 0.0, false),
        ("sinh", inf, false),
        ("sqrt", -inf, true),
        ("sqrt", -1.0, true),
        ("sqrt", 0.0, false),
        ("sqrt", inf, false),
        ("tan", -inf, true),
        ("tan", -core::f64::consts::FRAC_PI_2, false),
        ("tan", core::f64::consts::FRAC_PI_2, false),
        ("tan", inf, true),
        ("tanh", -inf, false),
        ("tanh", 0.0, false),
        ("tanh", inf, false),
    ];
    let two: &[(&str, f64, f64, bool)] = &[
        ("atan2", -inf, 0.0, false),
        ("atan2", 0.0, 0.0, false),
        ("atan2", inf, 0.0, false),
        ("atan2", 0.0, -inf, false),
        ("atan2", 0.0, inf, false),
        ("pow", -inf, -2.0, false),
        ("pow", -inf, -1.0, false),
        ("pow", -inf, 0.0, false),
        ("pow", -inf, 1.0, false),
        ("pow", -inf, 2.0, false),
        ("pow", -1e100, -10.0, true),
        ("pow", -1e100, 10.0, true),
        ("pow", -1.0, 1.5, true),
        ("pow", 0.0, -2.0, true),
        ("pow", 0.0, -1.0, true),
        ("pow", 0.5, -inf, false),
        ("pow", 0.5, inf, false),
        ("pow", 2.0, -inf, false),
        ("pow", 2.0, -1e100, true),
        ("pow", 2.0, 1e100, true),
        ("pow", 2.0, inf, false),
        ("pow", 1e100, -10.0, true),
        ("pow", 1e100, 10.0, true),
        ("pow", inf, -2.0, false),
        ("pow", inf, -1.0, false),
        ("pow", inf, 0.0, false),
        ("pow", inf, 1.0, false),
        ("pow", inf, 2.0, false),
    ];
    for &(f, x, err) in one {
        assert_eq!(call(f, x.to_bits(), 0).is_none(), err, "{f}({x})");
    }
    for &(f, x, y, err) in two {
        assert_eq!(
            call(f, x.to_bits(), y.to_bits()).is_none(),
            err,
            "{f}({x}, {y})"
        );
    }
    assert_eq!(atan(inf, true), Some(core::f64::consts::FRAC_PI_2));
    assert_eq!(tanh(inf, true), Some(1.0));
    assert_eq!(exp(f64::NEG_INFINITY, true), Some(0.0));
    assert_eq!(exp2(-1e100, true), Some(0.0));
}

/// `test_exp` (16 ulp, as Wine's `compare_double`) and `test_expf` (exact).
#[test]
fn wine_exp_tables() {
    let d: &[(f64, f64, bool)] = &[
        (f64::INFINITY, f64::INFINITY, false),
        (f64::NEG_INFINITY, 0.0, false),
        (0.0, 1.0, false),
        (1.0, 2.7182818284590451, false),
        (709.7, 1.6549840276802644e+308, false),
        (709.782712893384, 1.7976931348622732e+308, false),
        (709.782712893385, f64::INFINITY, true),
    ];
    for &(x, want, err) in d {
        let got = exp(x, true);
        assert_eq!(got.is_none(), err, "exp({x}, true)");
        if let Some(g) = got {
            assert!(
                g.to_bits().abs_diff(want.to_bits()) <= 16,
                "exp({x}, true) = {g:e}, want {want:e}"
            );
        }
    }
    let f: &[(f32, f32, bool)] = &[
        (f32::INFINITY, f32::INFINITY, false),
        (f32::NEG_INFINITY, 0.0, false),
        (0.0, 1.0, false),
        (1.0, 2.7182817, false),
        (88.72, 3.3931806e+38, false),
        (88.73, f32::INFINITY, true),
        (-103.97, 1.4012985e-45, false),
        (-103.98, 0.0, true),
    ];
    for &(x, want, err) in f {
        let got = expf(x, true);
        assert_eq!(got.is_none(), err, "expf({x}, true)");
        if let Some(g) = got {
            assert_eq!(g.to_bits(), want.to_bits(), "expf({x}, true)");
        }
    }
}

/// dlls/msvcrt/tests/misc.c `test_math_functions` on msvcrt.dll's face: NaN sets EDOM (declined);
/// the infinities are served with errno untouched; the NaN-preserving rows are declined too.
#[test]
fn wine_msvcrt_math_functions() {
    let (inf, nan) = (f64::INFINITY, f64::from_bits(0xfff0_0001_2345_6780));
    let nanf = f32::from_bits(0xff80_1234);
    assert_eq!(atan(nan, false), None);
    assert_eq!(atan(inf, false), Some(core::f64::consts::FRAC_PI_2));
    assert_eq!(atan(-inf, false), Some(-core::f64::consts::FRAC_PI_2));
    assert_eq!(tanh(nan, false), None);
    assert_eq!(tanh(inf, false), Some(1.0));
    assert_eq!(exp(nan, false), None);
    assert_eq!(exp(inf, false), Some(inf));
    for v in [cosh(nan, false), sinh(nan, false), tanh(nan, false)] {
        assert_eq!(v, None);
    }
    for v in [coshf(nanf, false), sinhf(nanf, false), tanhf(nanf, false)] {
        assert_eq!(v, None);
    }
}

/// msvcrt.dll lacks these exports (math.rs table): its face declines them, ucrtbase's serves.
#[test]
fn msvcrt_missing_exports() {
    for (f, d) in [
        ("exp2", exp2(1.0, false)),
        ("log2", log2(2.0, false)),
        ("cbrt", cbrt(8.0, false)),
        ("trunc", trunc(1.5, false)),
        ("round", round(1.5, false)),
    ] {
        assert_eq!(d, None, "msvcrt {f}");
    }
    for (f, d) in [
        ("exp2f", exp2f(1.0, false)),
        ("log2f", log2f(2.0, false)),
        ("cbrtf", cbrtf(8.0, false)),
        ("truncf", truncf(1.5, false)),
        ("roundf", roundf(1.5, false)),
    ] {
        assert_eq!(d, None, "msvcrt {f}");
    }
    assert_eq!(exp2(1.0, true), Some(2.0));
    assert_eq!(round(1.5, true), Some(2.0));
    assert_eq!(roundf(-2.5, true), Some(-3.0));
    assert_eq!(sin(0.0, false), Some(0.0));
    assert_eq!(hypotf(3.0, 4.0, false), Some(5.0));
}

/// msvcrt's `exp`/`atan`/`tanh` report a NaN through `math_error`, its `cosh`/`sinh`/`tanh`
/// quieten it (`test_math_functions`): every NaN is declined, so both faces stay Wine's.
#[test]
fn nan_declined_everywhere() {
    for f in NAMES {
        let (nan, one) = if f.ends_with('f') {
            (0xff80_1234u64, u64::from(1.0f32.to_bits()))
        } else {
            (0xfff0_0001_2345_6780, 1.0f64.to_bits())
        };
        assert!(call(f, nan, one).is_none(), "{f}(NaN)");
        if matches!(
            f,
            "pow" | "atan2" | "hypot" | "fmod" | "powf" | "atan2f" | "hypotf" | "fmodf"
        ) {
            assert!(call(f, one, nan).is_none(), "{f}(1, NaN)");
        }
    }
}

/// The exact functions against Rust's own (correctly rounded) answers, and no panic (overflow
/// checks are on in test builds) over raw bit patterns for every function.
#[test]
fn exact_functions_and_raw_bits() {
    let mut r = 0x9e37_79b9_7f4a_7c15u64;
    let mut next = || {
        r ^= r << 13;
        r ^= r >> 7;
        r ^= r << 17;
        r
    };
    for _ in 0..20000 {
        let a = next();
        let b = next();
        let x = f64::from_bits(a);
        if !x.is_nan() {
            assert_eq!(
                floor(x, true).map(f64::to_bits),
                Some(x.floor().to_bits()),
                "floor {x:e}"
            );
            assert_eq!(
                ceil(x, true).map(f64::to_bits),
                Some(x.ceil().to_bits()),
                "ceil {x:e}"
            );
            assert_eq!(
                trunc(x, true).map(f64::to_bits),
                Some(x.trunc().to_bits()),
                "trunc {x:e}"
            );
            assert_eq!(
                round(x, true).map(f64::to_bits),
                Some(x.round().to_bits()),
                "round {x:e}"
            );
            if x >= 0.0 {
                assert_eq!(sqrt(x, true).map(f64::to_bits), Some(x.sqrt().to_bits()));
            }
        }
        let xf = f32::from_bits(a as u32);
        if !xf.is_nan() {
            assert_eq!(
                floorf(xf, true).map(f32::to_bits),
                Some(xf.floor().to_bits()),
                "floorf {xf:e}"
            );
            assert_eq!(
                ceilf(xf, true).map(f32::to_bits),
                Some(xf.ceil().to_bits()),
                "ceilf {xf:e}"
            );
            assert_eq!(
                truncf(xf, true).map(f32::to_bits),
                Some(xf.trunc().to_bits()),
                "truncf {xf:e}"
            );
            assert_eq!(
                roundf(xf, true).map(f32::to_bits),
                Some(xf.round().to_bits()),
                "roundf {xf:e}"
            );
        }
        for f in NAMES {
            let _ = call(f, a, b);
            let _ = call(f, a & 0x800f_ffff_ffff_ffff, b);
            let _ = call(f, a & 0x8000_0000_007f_ffff, b & 0x807f_ffff);
        }
    }
}

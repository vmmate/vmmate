//! Unit tests on hand-encoded token streams: measuring, parsing, errors and ShaderInfo.

use super::*;
use crate::abi::{SamplerDim, Semantic, usage};

const END: u32 = 0x0000_ffff;

/// A source / destination parameter token.
fn reg(ty: u32, num: u32) -> u32 {
    0x8000_0000 | num | (ty & 7) << 28 | (ty & 0x18) << 8
}
fn dst(ty: u32, num: u32) -> u32 {
    reg(ty, num) | 0xf << 16
}
fn src(ty: u32, num: u32) -> u32 {
    reg(ty, num) | 0xe4 << 16
}
/// SM2+ instruction token with its length.
fn ins(op: u32, len: u32) -> u32 {
    op | len << 24
}

/// vs_2_0: dcl_position v0; dcl_texcoord3 v2; mova a0.x, c4.x; mov oPos, v0;
/// mov oT0, c[a0.x + 2]; def c2 (relatively addressed).
fn vs20() -> Vec<u32> {
    vec![
        0xfffe_0200,
        ins(31, 2),
        0x8000_0000,
        dst(1, 0),
        ins(31, 2),
        0x8000_0005 | 3 << 16,
        dst(1, 2),
        ins(81, 5),
        dst(2, 2),
        1f32.to_bits(),
        2f32.to_bits(),
        3f32.to_bits(),
        4f32.to_bits(),
        ins(46, 2),
        reg(3, 0) | 1 << 16,
        reg(2, 4),
        ins(1, 2),
        dst(4, 0),
        src(1, 0),
        ins(1, 3),
        dst(6, 0),
        src(2, 2) | 1 << 13,
        reg(3, 0),
        END,
    ]
}

#[test]
fn measure_sm2_with_comments_and_limits() {
    let mut t = vs20();
    // a comment block (2 tokens) after the version token
    t.splice(1..1, [0x0002_fffe, 0x1234_5678, 0x0000_ffff]);
    let n = t.len();
    assert_eq!(measure(|i| t[i], n), Some(n));
    assert_eq!(measure(|i| t[i], n - 1), None);
    // the END-looking token inside the comment is skipped
    assert_eq!(
        measure(|i| t.get(i).copied().unwrap_or(0), 1 << 20),
        Some(n)
    );
    assert_eq!(measure(|_| 0x1234_0000, 100), None);
    assert_eq!(measure(|_| 0, 0), None);
}

#[test]
fn measure_sm1_uses_operand_counts() {
    // ps_1_1: def c0 (5 params); tex t0 (1); mul r0, t0, c0 (3); end
    let t = [
        0xffff_0101,
        81,
        dst(2, 0),
        0,
        0x8000_0000,
        0,
        0,
        66,
        dst(3, 0),
        5,
        dst(0, 0),
        src(3, 0),
        src(2, 0),
        END,
    ];
    assert_eq!(measure(|i| t[i], t.len()), Some(t.len()));
    let p = parse(&t).unwrap();
    assert_eq!(p.version(), (1, 1));
    assert_eq!(p.len(), 3);
}

#[test]
fn vertex_info_and_relative_defs() {
    let p = parse(&vs20()).unwrap();
    assert!(p.is_vertex());
    let (bytes, info) = translate_vs(&p, &VsVariant::default()).unwrap();
    assert!(vmmate_dxbc::msl::translate(&bytes).is_ok());
    assert_eq!(
        info.inputs,
        vec![
            (Semantic::new(usage::POSITION, 0), 0),
            (Semantic::new(usage::TEXCOORD, 3), 2)
        ]
    );
    assert_eq!(info.varyings, crate::abi::LEGACY_OUTPUTS.to_vec());
    // relative addressing: the whole file, and the def for the device
    assert_eq!(info.float_constants, crate::abi::VS_FLOAT_CONSTANTS);
    assert_eq!(info.defs, vec![(2, [1.0, 2.0, 3.0, 4.0])]);
    assert_eq!(p.info(), info);
    assert_eq!(
        translate_ps(&p, &PsVariant::default()),
        Err(Error::WrongStage)
    );
}

#[test]
fn pixel_info() {
    // ps_2_0: dcl t1; dcl_cube s3; texld r0, t1, s3; mul r0, r0, c7; mov oC0, r0
    let t = [
        0xffff_0200,
        ins(31, 2),
        0x8000_0000,
        dst(3, 1),
        ins(31, 2),
        0x9800_0000,
        dst(10, 3),
        ins(66, 3),
        dst(0, 0),
        src(3, 1),
        src(10, 3),
        ins(5, 3),
        dst(0, 0),
        src(0, 0),
        src(2, 7),
        ins(1, 2),
        dst(8, 0),
        src(0, 0),
        END,
    ];
    let info = parse(&t).unwrap().info();
    assert!(!info.vertex);
    assert_eq!(info.float_constants, 8);
    assert_eq!(info.samplers[3], SamplerDim::Cube);
    assert_eq!(info.samplers[0], SamplerDim::None);
    assert_eq!(info.varyings, vec![Semantic::new(usage::TEXCOORD, 1)]);
    assert_eq!(info.targets, 1);
    assert!(info.defs.is_empty());
    assert!(!info.int_bool);
}

#[test]
fn malformed_streams_are_errors() {
    let bad: &[&[u32]] = &[
        &[],
        &[0x1234_0200, END],
        &[0xfffe_0200],
        // length past the end
        &[0xfffe_0200, ins(1, 9), dst(0, 0)],
        // length disagrees with the parameters
        &[0xfffe_0200, ins(1, 3), dst(0, 0), src(0, 0), src(0, 0), END],
        // unknown opcode
        &[0xfffe_0200, ins(0x77, 0), END],
        // parameter token without bit 31
        &[0xfffe_0200, ins(1, 2), 0, src(0, 0), END],
        // comment past the end
        &[0xfffe_0200, 0x0010_fffe, END],
    ];
    for t in bad {
        assert!(matches!(parse(t), Err(Error::Malformed(_))), "{t:x?}");
    }
    assert!(matches!(
        parse(&[0xfffe_01ff, END]),
        Err(Error::Unsupported(_))
    ));
    // parses, but r40 is not a register; break outside a loop
    for t in [
        vec![0xffff_0200, ins(1, 2), dst(8, 0), src(0, 40), END],
        vec![0xffff_0300, ins(44, 0), END],
        vec![0xffff_0300, ins(40, 1), src(14, 0), END],
    ] {
        let p = parse(&t).unwrap();
        assert!(
            matches!(
                translate_ps(&p, &PsVariant::default()),
                Err(Error::Malformed(_))
            ),
            "{t:x?}"
        );
    }
}

#[test]
fn errors_display() {
    assert!(
        Error::Unsupported("x".into())
            .to_string()
            .contains("unsupported")
    );
    assert!(
        Error::Malformed("y".into())
            .to_string()
            .contains("malformed")
    );
}

#[test]
fn constant_registers_past_the_version_are_refused() {
    // (version token, constant index): def c#, 1.0 x4 then add r0, v0, c# (section R rule).
    let shader = |version: u32, n: u32| {
        let len = |l: u32| {
            if version & 0xff00 >= 0x200 {
                l << 24
            } else {
                0
            }
        };
        vec![
            version,
            0x51 | len(5),
            0xa00f_0000 | n,
            0x3f80_0000,
            0x3f80_0000,
            0x3f80_0000,
            0x3f80_0000,
            0x02 | len(3),
            0x800f_0000,
            0x90e4_0000,
            0xa0e4_0000 | n,
            END,
        ]
    };
    for (version, ok, bad) in [
        (0xfffe_0101, 255, 256),
        (0xfffe_0300, 255, 256),
        (0xffff_0101, 7, 8),
        (0xffff_0200, 31, 32),
        (0xffff_0300, 223, 224),
    ] {
        assert!(parse(&shader(version, ok)).is_ok(), "{version:#x} c{ok}");
        assert!(parse(&shader(version, bad)).is_err(), "{version:#x} c{bad}");
    }
    // ps_2_0 has no integer or boolean constants: defb b0, true
    let p = [0xffff_0200, 0x2f | 2 << 24, 0xe00f_0800, 1, END];
    assert!(parse(&p).is_err());
    let p = [0xffff_0300, 0x2f | 2 << 24, 0xe00f_0800, 1, END];
    assert!(parse(&p).is_ok());
}

/// Opcode names of a translated shader's program.
fn ops(bytes: &[u8]) -> Vec<&'static str> {
    let c = vmmate_dxbc::Container::parse(bytes).unwrap();
    vmmate_dxbc::program::decode(c.program().unwrap())
        .unwrap()
        .iter()
        .map(|i| i.op.name)
        .collect()
}

/// Inputs fed by integer vertex elements (UBYTE4 bone indices, SHORT2/4: Source's models,
/// games-steam.md) are converted to float once at entry, unsigned with utof and signed with
/// itof; the default variant reads its inputs as they come.
#[test]
fn integer_inputs_convert_at_entry() {
    let p = parse(&vs20()).unwrap();
    let (plain, _) = translate_vs(&p, &VsVariant::default()).unwrap();
    let o = ops(&plain);
    assert!(!o.contains(&"utof") && !o.contains(&"itof"), "{o:?}");
    let v = VsVariant {
        uint_inputs: 1 << 0,
        sint_inputs: 1 << 2,
        ..VsVariant::default()
    };
    let (conv, info) = translate_vs(&p, &v).unwrap();
    assert!(vmmate_dxbc::msl::translate(&conv).is_ok());
    let o = ops(&conv);
    assert_eq!(o.iter().filter(|n| **n == "utof").count(), 1, "{o:?}");
    assert_eq!(o.iter().filter(|n| **n == "itof").count(), 1, "{o:?}");
    // the same inputs and signature: only the reads change
    assert_eq!(info.inputs, p.info().inputs);
    // an input the shader does not declare stays unconverted (no conversion emitted)
    let v = VsVariant {
        uint_inputs: 1 << 5,
        ..VsVariant::default()
    };
    let (other, _) = translate_vs(&p, &v).unwrap();
    assert!(!ops(&other).contains(&"utof"));
}

/// Evaluates the translated prologue's conversion of input `n` (the layout feeding `word` in
/// its .x): runs the leading mov/bfe/convert/mul/max instructions on temps and returns the
/// temp the bfe wrote. A check of the emitted code, not of a reference model.
fn eval_unpack(bytes: &[u8], n: u32, word: u32) -> [f32; 4] {
    use vmmate_dxbc::opcodes::reg as dreg;
    use vmmate_dxbc::program::Select;
    let c = vmmate_dxbc::Container::parse(bytes).unwrap();
    let prog = vmmate_dxbc::program::decode(c.program().unwrap()).unwrap();
    let mut temps = std::collections::BTreeMap::<u64, [u32; 4]>::new();
    let mut target = None;
    for i in prog.iter().filter(|i| !i.op.name.starts_with("dcl")) {
        if !matches!(
            i.op.name,
            "mov" | "ubfe" | "ibfe" | "utof" | "itof" | "mul" | "max"
        ) {
            break;
        }
        let read = |o: &vmmate_dxbc::program::Operand| -> Option<[u32; 4]> {
            let v = match o.ty {
                dreg::IMMEDIATE32 if o.imm.len() == 4 => [o.imm[0], o.imm[1], o.imm[2], o.imm[3]],
                dreg::IMMEDIATE32 => [o.imm[0]; 4],
                dreg::TEMP => *temps.get(&o.indices[0].imm)?,
                dreg::INPUT if o.indices[0].imm == u64::from(n) => [word, 0, 0, 0],
                _ => return None,
            };
            Some(match o.select {
                Select::Swizzle(s) => s.map(|k| v[usize::from(k)]),
                Select::Select1(k) => [v[usize::from(k)]; 4],
                _ => v,
            })
        };
        let d = &i.operands[0];
        let (dreg::TEMP, Select::Mask(mask)) = (d.ty, d.select) else {
            continue;
        };
        let Some(s) = i.operands[1..].iter().map(read).collect::<Option<Vec<_>>>() else {
            continue;
        };
        let f = f32::from_bits;
        let bfe = |w: u32, off: u32, x: u32, signed: bool| {
            if w == 0 {
                return 0;
            }
            let v = x >> off & ((1 << w) - 1);
            if signed && v >> (w - 1) != 0 {
                v | !((1 << w) - 1)
            } else {
                v
            }
        };
        let r: [u32; 4] = std::array::from_fn(|k| match i.op.name {
            "mov" => s[0][k],
            "ubfe" | "ibfe" => bfe(s[0][k], s[1][k], s[2][k], i.op.name == "ibfe"),
            "utof" => (s[0][k] as f32).to_bits(),
            "itof" => (s[0][k] as i32 as f32).to_bits(),
            "mul" => (f(s[0][k]) * f(s[1][k])).to_bits(),
            _ => f(s[0][k]).max(f(s[1][k])).to_bits(),
        });
        if matches!(i.op.name, "ubfe" | "ibfe") {
            target = Some(d.indices[0].imm);
        }
        let e = temps.entry(d.indices[0].imm).or_insert([0; 4]);
        for k in 0..4 {
            if mask & (1 << k) != 0 {
                e[k] = r[k];
            }
        }
    }
    temps[&target.expect("no bitfield extract")].map(f32::from_bits)
}

/// UDEC3 and DEC3N (D3DDECLTYPE 13, 14) fetch one 32-bit word that the prologue unpacks:
/// UDEC3 to (x, y, z, 1) unnormalized, DEC3N to (x, y, z) / 511 with -512 clamped to -1 and
/// w = 1 (the 2-bit field is ignored); the plain variant converts nothing.
#[test]
fn packed_inputs_unpack_at_entry() {
    let p = parse(&vs20()).unwrap();
    let word = |x: u32, y: u32, z: u32, w: u32| x | y << 10 | z << 20 | w << 30;
    let packed = crate::abi::PackedInputs {
        udec3: 1 << 0,
        dec3n: 1 << 2,
    };
    let (dxbc, info) = translate_vs_packed(&p, &VsVariant::default(), packed).unwrap();
    assert!(vmmate_dxbc::msl::translate(&dxbc).is_ok());
    let o = ops(&dxbc);
    assert_eq!(o.iter().filter(|n| **n == "ubfe").count(), 1, "{o:?}");
    assert_eq!(o.iter().filter(|n| **n == "ibfe").count(), 1, "{o:?}");
    assert_eq!(info.inputs, p.info().inputs);
    assert_eq!(
        eval_unpack(&dxbc, 0, word(0, 1023, 512, 3)),
        [0.0, 1023.0, 512.0, 1.0]
    );
    assert_eq!(
        eval_unpack(&dxbc, 0, word(7, 8, 9, 0)),
        [7.0, 8.0, 9.0, 1.0]
    );
    // DEC3N: 511 -> 1, 0x200 (-512) -> -1 (clamped), 0x3ff (-1) -> -1/511
    let v = eval_unpack(&dxbc, 2, word(511, 0x200, 0x3ff, 2));
    assert_eq!(v[0], 1.0);
    assert_eq!(v[1], -1.0);
    assert!((v[2] + 1.0 / 511.0).abs() < 1e-7, "{v:?}");
    assert_eq!(v[3], 1.0);
    let v = eval_unpack(&dxbc, 2, word(0, 0x100, 0x2ff, 0));
    assert_eq!(v[0], 0.0);
    assert!((v[1] - 256.0 / 511.0).abs() < 1e-6, "{v:?}");
    assert!((v[2] + 257.0 / 511.0).abs() < 1e-6, "{v:?}");
    // the default variant and an input the shader does not declare: no unpack
    let (plain, _) = translate_vs(&p, &VsVariant::default()).unwrap();
    assert!(!ops(&plain).contains(&"ubfe"));
    let other = crate::abi::PackedInputs {
        udec3: 1 << 5,
        dec3n: 1 << 6,
    };
    let (none, _) = translate_vs_packed(&p, &VsVariant::default(), other).unwrap();
    assert_eq!(none, plain);
    // packed beside integer inputs: each input converted once
    let v = VsVariant {
        uint_inputs: 1 << 2,
        ..VsVariant::default()
    };
    let one = crate::abi::PackedInputs {
        udec3: 1 << 0,
        dec3n: 0,
    };
    let (both, _) = translate_vs_packed(&p, &v, one).unwrap();
    let o = ops(&both);
    assert_eq!(
        (
            o.iter().filter(|n| **n == "ubfe").count(),
            o.iter().filter(|n| **n == "utof").count()
        ),
        (1, 2),
        "{o:?}"
    );
}

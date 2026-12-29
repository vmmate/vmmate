//! D3DDisassemble for Shader Model 4/5 DXBC, over vmmate-dxbc's decoder (block DC1). The
//! text matches Wine's d3dcompiler (vkd3d-shader's D3D assembly) byte for byte, the output this
//! export gave before DC1. The format was taken from Wine's output on a corpus of 324 shaders
//! (`tools/disasm-dump.c`), never from its source. Anything the formatter has not been checked on
//! (an opcode or declaration outside its table, extended opcode tokens, precise or
//! min-precision bits, non-finite literals, SM1-3 bytecode, DXIL) declines to Wine.

use std::fmt::Write;
use vmmate_dxbc::ShaderKind;
use vmmate_dxbc::opcodes::reg;
use vmmate_dxbc::program::{self, Instruction, Operand, Select};

/// An operand's data type, which picks how a literal prints.
#[derive(Clone, Copy, PartialEq, Eq)]
enum T {
    F,
    I,
    U,
    /// A resource, sampler or other operand that is never a literal.
    R,
}

use T::{F, I, R, U};

/// Printed name and operand types (destinations first) of the instructions we format.
fn alu(code: u32) -> Option<(&'static str, &'static [T])> {
    Some(match code {
        0x00 => ("add", &[F, F, F]),
        0x01 => ("and", &[U, U, U]),
        0x0e => ("div", &[F, F, F]),
        0x0f => ("dp2", &[F, F, F]),
        0x10 => ("dp3", &[F, F, F]),
        0x11 => ("dp4", &[F, F, F]),
        0x18 => ("eq", &[U, F, F]),
        0x19 => ("exp", &[F, F]),
        0x1a => ("frc", &[F, F]),
        0x1b => ("ftoi", &[I, F]),
        0x1c => ("ftou", &[U, F]),
        0x1d => ("ge", &[U, F, F]),
        0x1e => ("iadd", &[I, I, I]),
        0x20 => ("ieq", &[U, I, I]),
        0x21 => ("ige", &[U, I, I]),
        0x22 => ("ilt", &[U, I, I]),
        0x23 => ("imad", &[I, I, I, I]),
        0x24 => ("imax", &[I, I, I]),
        0x25 => ("imin", &[I, I, I]),
        0x27 => ("ine", &[U, I, I]),
        0x28 => ("ineg", &[I, I]),
        0x29 => ("ishl", &[I, I, I]),
        0x2a => ("ishr", &[I, I, I]),
        0x2b => ("itof", &[F, I]),
        0x2f => ("log", &[F, F]),
        0x31 => ("lt", &[U, F, F]),
        0x32 => ("mad", &[F, F, F, F]),
        0x33 => ("min", &[F, F, F]),
        0x34 => ("max", &[F, F, F]),
        0x36 => ("mov", &[F, F]),
        0x37 => ("movc", &[F, U, F, F]),
        0x38 => ("mul", &[F, F, F]),
        0x39 => ("ne", &[U, F, F]),
        0x3b => ("not", &[U, U]),
        0x3c => ("or", &[U, U, U]),
        0x40 => ("round_ne", &[F, F]),
        0x41 => ("round_ni", &[F, F]),
        0x42 => ("round_pi", &[F, F]),
        0x43 => ("round_z", &[F, F]),
        0x44 => ("rsq", &[F, F]),
        0x4b => ("sqrt", &[F, F]),
        0x4f => ("ult", &[U, U, U]),
        0x50 => ("uge", &[U, U, U]),
        0x53 => ("umax", &[U, U, U]),
        0x54 => ("umin", &[U, U, U]),
        0x55 => ("ushr", &[U, U, U]),
        0x56 => ("utof", &[F, U]),
        0x57 => ("xor", &[U, U, U]),
        0x0b => ("dsx", &[F, F]),
        0x0c => ("dsy", &[F, F]),
        0x45 => ("sample", &[F, F, R, R]),
        0x46 => ("sample_c", &[F, F, R, R, F]),
        0x47 => ("sample_c_lz", &[F, F, R, R, F]),
        0x48 => ("sample_l", &[F, F, R, R, F]),
        0x49 => ("sample_d", &[F, F, R, R, F, F]),
        0x4a => ("sample_b", &[F, F, R, R, F]),
        0x2d => ("ld", &[F, I, R]),
        0x2e => ("ld2dms", &[F, I, R, I]),
        0x7c => ("deriv_rty_coarse", &[F, F]),
        0x7d => ("deriv_rty_fine", &[F, F]),
        0x26 => ("imul", &[I, I, I, I]),
        0x4e => ("udiv", &[U, U, U, U]),
        0x51 => ("umul", &[U, U, U, U]),
        0x81 => ("rcp", &[F, F]),
        0x82 => ("f32tof16", &[U, F]),
        0x83 => ("f16tof32", &[F, U]),
        0x86 => ("countbits", &[U, U]),
        0x87 => ("firstbit_hi", &[U, U]),
        0x88 => ("firstbit_lo", &[U, U]),
        0x89 => ("firstbit_shi", &[U, I]),
        0x8a => ("ubfe", &[U, U, U, U]),
        0x8b => ("ibfe", &[I, I, I, I]),
        0x8c => ("bfi", &[U, U, U, U, U]),
        0x8d => ("bfrev", &[U, U]),
        0x8e => ("swapc", &[F, F, U, F, F]),
        0x6e => ("sample_pos", &[F, R, U]),
        // value operands whose type follows the resource: a literal there declines (R)
        0xa4 => ("store_uav_typed", &[R, U, R]),
        0xa5 => ("ld_raw", &[F, U, R]),
        0xa6 => ("store_raw", &[R, U, R]),
        0xa7 => ("ld_structured", &[F, U, U, R]),
        0xa8 => ("store_structured", &[R, U, U, R]),
        0xad => ("atomic_iadd", &[R, U, I]),
        0xb4 => ("imm_atomic_iadd", &[I, R, U, I]),
        _ => return None,
    })
}

/// Blocks and flow control: name, whether it carries a nz/z test, indent change before and
/// after the line.
fn flow(code: u32) -> Option<(&'static str, bool, i32, i32)> {
    Some(match code {
        0x02 => ("break", false, 0, 0),
        0x03 => ("breakp", true, 0, 0),
        0x07 => ("continue", false, 0, 0),
        0x08 => ("continuec", true, 0, 0),
        0x0d => ("discard", true, 0, 0),
        0x0a => ("default", false, 0, 0),
        0x12 => ("else", false, -1, 1),
        0x13 => ("emit", false, 0, 0),
        0x09 => ("cut", false, 0, 0),
        0x15 => ("endif", false, -1, 0),
        0x16 => ("endloop", false, -1, 0),
        0x17 => ("endswitch", false, -1, 0),
        0x1f => ("if", true, 0, 1),
        0x30 => ("loop", false, 0, 1),
        0x3e => ("ret", false, 0, 0),
        0x3f => ("retp", true, 0, 0),
        0x4c => ("switch", false, 0, 1),
        _ => return None,
    })
}

const COMPONENTS: [char; 4] = ['x', 'y', 'z', 'w'];

/// C's `%.8e` of a finite float.
fn float(v: f32) -> String {
    let s = format!("{:.8e}", f64::from(v));
    let (m, e) = s.split_once('e').unwrap_or((&s, "0"));
    let e: i32 = e.parse().unwrap_or(0);
    format!("{m}e{}{:02}", if e < 0 { '-' } else { '+' }, e.abs())
}

fn literal(w: u32, t: T) -> Option<String> {
    Some(match t {
        F => {
            let v = f32::from_bits(w);
            if !v.is_finite() {
                return None;
            }
            float(v)
        }
        I => (w as i32).to_string(),
        U => w.to_string(),
        R => return None,
    })
}

fn prefix(ty: u32) -> Option<&'static str> {
    Some(match ty {
        reg::TEMP => "r",
        reg::INPUT => "v",
        reg::OUTPUT => "o",
        reg::SAMPLER => "s",
        reg::RESOURCE => "t",
        reg::CONSTANT_BUFFER => "cb",
        reg::UNORDERED_ACCESS_VIEW => "u",
        reg::THREAD_GROUP_SHARED_MEMORY => "g",
        _ => return None,
    })
}

/// Registers that stand alone (no index).
fn special(ty: u32) -> Option<&'static str> {
    Some(match ty {
        reg::INPUT_THREAD_GROUP_ID => "vThreadGroupID",
        reg::INPUT_THREAD_ID => "vThreadID",
        reg::INPUT_THREAD_ID_IN_GROUP => "vThreadIDInGroup",
        reg::INPUT_THREAD_ID_IN_GROUP_FLATTENED => "vThreadIDInGroupFlattened",
        reg::INPUT_FORK_INSTANCE_ID => "vForkInstanceId",
        reg::INPUT_PRIMITIVEID => "vPrim",
        reg::NULL => "null",
        reg::OUTPUT_DEPTH => "oDepth",
        _ => return None,
    })
}

fn index(i: &program::Index) -> Option<String> {
    let imm = u32::try_from(i.imm).ok()?;
    Some(match &i.rel {
        None => imm.to_string(),
        Some(r) => format!("{} + {imm}", operand(r, I)?),
    })
}

/// One operand as Wine prints it.
fn operand(o: &Operand, t: T) -> Option<String> {
    if o.min_precision != 0 || o.nonuniform {
        return None;
    }
    let mut s = String::new();
    if o.ty == reg::IMMEDIATE32 {
        let parts: Option<Vec<String>> = o.imm.iter().map(|&w| literal(w, t)).collect();
        s = format!("l({})", parts?.join(", "));
    } else if let Some(n) = special(o.ty) {
        if !o.indices.is_empty() {
            return None;
        }
        s.push_str(n);
    } else {
        let p = prefix(o.ty)?;
        s.push_str(p);
        let attached = o.indices.first().is_some_and(|i| i.rel.is_none())
            && !(o.ty == reg::INPUT && o.indices.len() == 2);
        for (k, i) in o.indices.iter().enumerate() {
            if k == 0 && attached {
                s.push_str(&index(i)?);
            } else {
                write!(s, "[{}]", index(i)?).ok()?;
            }
        }
        if o.indices.is_empty() {
            return None;
        }
    }
    match o.select {
        _ if o.ty == reg::IMMEDIATE32 => {}
        Select::None => {}
        Select::Mask(m) => {
            s.push('.');
            s.extend((0..4).filter(|b| m & (1 << b) != 0).map(|b| COMPONENTS[b]));
        }
        // a replicated component prints once
        Select::Swizzle(w) if w.iter().all(|&c| c == w[0]) => {
            s.push('.');
            s.push(COMPONENTS[usize::from(w[0] & 3)]);
        }
        Select::Swizzle(w) => {
            s.push('.');
            s.extend(w.iter().map(|&c| COMPONENTS[usize::from(c & 3)]));
        }
        Select::Select1(c) => {
            s.push('.');
            s.push(COMPONENTS[usize::from(c & 3)]);
        }
    }
    Some(match o.modifier {
        0 => s,
        1 => format!("-{s}"),
        2 => format!("|{s}|"),
        3 => format!("-|{s}|"),
        _ => return None,
    })
}

fn operands(ops: &[Operand], types: &[T]) -> Option<String> {
    if ops.len() != types.len() {
        return None;
    }
    let v: Option<Vec<String>> = ops.iter().zip(types).map(|(o, &t)| operand(o, t)).collect();
    Some(v?.join(", "))
}

const RETURN_TYPES: [&str; 7] = ["", "unorm", "snorm", "int", "uint", "float", "mixed"];

fn resource_dim(d: u32) -> Option<&'static str> {
    Some(match d {
        1 => "buffer",
        2 => "texture1d",
        3 => "texture2d",
        5 => "texture3d",
        6 => "texturecube",
        7 => "texture1darray",
        8 => "texture2darray",
        10 => "texturecubearray",
        _ => return None,
    })
}

fn interpolation(m: u32) -> Option<&'static str> {
    Some(match m {
        1 => "constant",
        2 => "linear",
        4 => "linear noperspective",
        _ => return None,
    })
}

fn system_value(v: u32) -> Option<&'static str> {
    Some(match v {
        1 => "position",
        2 => "clip_distance",
        3 => "cull_distance",
        4 => "render_target_array_index",
        5 => "viewport_array_index",
        6 => "vertex_id",
        8 => "instance_id",
        9 => "is_front_face",
        10 => "sample_index",
        _ => return None,
    })
}

/// A declaration's line.
fn declaration(ins: &Instruction) -> Option<String> {
    let c = ins.controls;
    let op0 = || ins.operands.first().and_then(|o| operand(o, R));
    let raw0 = || ins.raw.first().copied();
    Some(match ins.op.code {
        0x6a => {
            const FLAGS: [(u32, &str); 3] = [
                (1, "refactoringAllowed"),
                (4, "forceEarlyDepthStencil"),
                (8, "enableRawAndStructuredBuffers"),
            ];
            if c & !0xd != 0 || c == 0 {
                return None;
            }
            let names: Vec<&str> = FLAGS
                .iter()
                .filter(|(b, _)| c & b != 0)
                .map(|(_, n)| *n)
                .collect();
            format!("dcl_globalFlags {}", names.join(" | "))
        }
        0x59 => {
            let o = ins.operands.first()?;
            if o.indices.len() != 2 || c > 1 || !ins.raw.is_empty() {
                return None;
            }
            let (Ok(n), Ok(size)) = (
                u32::try_from(o.indices[0].imm),
                u32::try_from(o.indices[1].imm),
            ) else {
                return None;
            };
            let access = if c == 0 {
                "immediateIndexed"
            } else {
                "dynamicIndexed"
            };
            format!("dcl_constantBuffer cb{n}[{size}], {access}")
        }
        0x5a => match c {
            0 => format!("dcl_sampler {}", op0()?),
            1 => format!("dcl_sampler {}, comparisonMode", op0()?),
            _ => return None,
        },
        0x58 => {
            let dim = resource_dim(c & 0x1f)?;
            if c >> 5 != 0 {
                return None;
            }
            let rt = raw0()?;
            let comp: Option<Vec<&str>> = (0..4)
                .map(|k| {
                    RETURN_TYPES
                        .get(((rt >> (4 * k)) & 0xf) as usize)
                        .copied()
                        .filter(|s| !s.is_empty())
                })
                .collect();
            format!("dcl_resource_{dim} ({}) {}", comp?.join(","), op0()?)
        }
        0x9c if c >> 5 == 0 => {
            let dim = resource_dim(c & 0x1f)?;
            let rt = raw0()?;
            let comp: Option<Vec<&str>> = (0..4)
                .map(|k| {
                    RETURN_TYPES
                        .get(((rt >> (4 * k)) & 0xf) as usize)
                        .copied()
                        .filter(|s| !s.is_empty())
                })
                .collect();
            format!("dcl_uav_typed_{dim} ({}) {}", comp?.join(","), op0()?)
        }
        0x9d if c == 0 => format!("dcl_uav_raw {}", op0()?),
        0x9e if c == 0 => format!("dcl_uav_structured {}, {}", op0()?, raw0()?),
        0xa1 if c == 0 => format!("dcl_resource_raw {}", op0()?),
        0xa2 if c == 0 => format!("dcl_resource_structured {}, {}", op0()?, raw0()?),
        0x9f if c == 0 => format!("dcl_tgsm_raw {}, {}", op0()?, raw0()?),
        0xa0 if c == 0 && ins.raw.len() == 2 => {
            format!(
                "dcl_tgsm_structured {}, {}, {}",
                op0()?,
                ins.raw[0],
                ins.raw[1]
            )
        }
        0x5b if c == 0 => format!("dcl_index_range {} {}", op0()?, raw0()?),
        0x5d if c == 1 => "dcl_inputPrimitive pointlist".to_string(),
        0x5c if c == 5 => "dcl_outputTopology trianglestrip".to_string(),
        0x5e if c == 0 => format!("dcl_maxOutputVertexCount {}", raw0()?),
        0x5f if c == 0 => format!("dcl_input {}", op0()?),
        0x65 if c == 0 => format!("dcl_output {}", op0()?),
        0x62 => format!("dcl_input_ps {} {}", interpolation(c)?, op0()?),
        0x60 | 0x61 | 0x66 | 0x67 if c == 0 => {
            let name = match ins.op.code {
                0x60 => "dcl_input_sgv",
                0x61 => "dcl_input_siv",
                0x66 => "dcl_output_sgv",
                _ => "dcl_output_siv",
            };
            format!("{name} {}, {}", op0()?, system_value(raw0()?)?)
        }
        // an sgv's interpolation mode is not printed
        0x63 => format!("dcl_input_ps_sgv {}, {}", op0()?, system_value(raw0()?)?),
        0x64 => format!(
            "dcl_input_ps_siv {} {}, {}",
            interpolation(c)?,
            op0()?,
            system_value(raw0()?)?
        ),
        0x68 if c == 0 => format!("dcl_temps {}", raw0()?),
        0x9b if c == 0 && ins.raw.len() == 3 => {
            format!(
                "dcl_thread_group {}, {}, {}",
                ins.raw[0], ins.raw[1], ins.raw[2]
            )
        }
        _ => return None,
    })
}

/// Deepest block nesting served (indent grows the text quadratically; deeper declines to Wine).
const MAX_DEPTH: i32 = 64;

/// The disassembly text, or None to decline.
#[must_use]
pub fn disassemble(data: &[u8]) -> Option<Vec<u8>> {
    let chunks = crate::container::parse(data)?;
    let prog = crate::container::find(&chunks, &[b"SHEX", b"SHDR"])?;
    let h = vmmate_dxbc::program_header(prog.data)?;
    let kind = match h.kind {
        ShaderKind::Pixel => "ps",
        ShaderKind::Vertex => "vs",
        ShaderKind::Geometry => "gs",
        ShaderKind::Compute => "cs",
        _ => return None,
    };
    if !(4..=5).contains(&h.major) || h.minor > 1 {
        return None;
    }
    let ins = program::decode(prog.data).ok()?;
    let mut out = format!("{kind}_{}_{}\n", h.major, h.minor);
    let mut depth: i32 = 0;
    for i in &ins {
        if !i.ext.is_empty() {
            return None;
        }
        let (line, before, after) = if let Some((name, test, before, after)) = flow(i.op.code) {
            let c = i.controls;
            let name = if test {
                if c & !0x80 != 0 {
                    return None;
                }
                format!("{name}_{}", if c & 0x80 != 0 { "nz" } else { "z" })
            } else {
                if c != 0 {
                    return None;
                }
                name.to_string()
            };
            let ops = match i.op.code {
                0x4c => operands(&i.operands, &[I])?,
                _ if test => operands(&i.operands, &[U])?,
                _ if i.operands.is_empty() => String::new(),
                _ => return None,
            };
            let line = if ops.is_empty() {
                name
            } else {
                format!("{name} {ops}")
            };
            (line, before, after)
        } else if matches!(i.op.code, 0x3d | 0x6f) {
            // resinfo (_rcpFloat, _uint) and sample_info (_uint): the return type in controls
            let (name, max) = if i.op.code == 0x3d {
                ("resinfo", 2)
            } else {
                ("sample_info", 1)
            };
            let c = i.controls;
            if c > max || !i.raw.is_empty() {
                return None;
            }
            let suffix = match (i.op.code, c) {
                (_, 0) => "",
                (0x3d, 1) => "_rcpFloat",
                _ => "_uint",
            };
            let types: &[T] = if i.op.code == 0x3d {
                &[F, U, R]
            } else {
                &[F, R]
            };
            (
                format!("{name}{suffix} {}", operands(&i.operands, types)?),
                0,
                0,
            )
        } else if i.op.code == 0x06 {
            // case: its literal, inside the switch's indent
            (format!("case {}", operands(&i.operands, &[I])?), 0, 0)
        } else if let Some((name, types)) = alu(i.op.code) {
            // controls: saturate (bit 2) only
            if i.controls & !0x4 != 0 || !i.raw.is_empty() {
                return None;
            }
            let sat = if i.saturate { "_sat" } else { "" };
            (
                format!("{name}{sat} {}", operands(&i.operands, types)?),
                0,
                0,
            )
        } else {
            (declaration(i)?, 0, 0)
        };
        depth += before;
        if !(0..=MAX_DEPTH).contains(&depth) {
            return None;
        }
        for _ in 0..depth {
            out.push_str("    ");
        }
        out.push_str(&line);
        out.push('\n');
        depth += after;
    }
    Some(out.into_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn floats_print_like_c() {
        assert_eq!(float(1.0), "1.00000000e+00");
        assert_eq!(float(0.1), "1.00000001e-01");
        assert_eq!(float(-1.0), "-1.00000000e+00");
        assert_eq!(float(0.0), "0.00000000e+00");
        assert_eq!(float(1.5625e-3), "1.56250002e-03");
        assert_eq!(float(1.0e10), "1.00000000e+10");
    }

    #[test]
    fn wine_test_blob() {
        let d = std::fs::read(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/wine/blob_000_test_blob_part.dxbc"
        ))
        .unwrap();
        assert_eq!(
            disassemble(&d).as_deref(),
            Some(&b"vs_4_0\ndcl_input v0.xyzw\ndcl_output_siv o0.xyzw, position\nmov o0.xyzw, v0.xyzw\nret\n"[..])
        );
        assert_eq!(disassemble(b"DXBC"), None);
    }

    /// The differential against Wine (DC1_DISASM_WINE: tools/disasm-dump.c's output over a
    /// corpus): every shader is either byte-identical or declined.
    #[test]
    #[ignore = "needs DC1_DISASM_WINE (tools/disasm-dump.c output) and its corpus"]
    fn against_wine() {
        let dump = std::fs::read_to_string(std::env::var("DC1_DISASM_WINE").unwrap()).unwrap();
        let (mut same, mut declined, mut differ) = (0, 0, 0);
        for line in dump.lines() {
            let Some(rest) = line.strip_prefix("== Z:") else {
                continue;
            };
            let path = rest.split(" hr=").next().unwrap().replace('\\', "/");
            let data = std::fs::read(&path).unwrap();
            let wine = line.split(" hex=").nth(1).map(|h| {
                (0..h.len() / 2)
                    .map(|k| u8::from_str_radix(&h[2 * k..2 * k + 2], 16).unwrap())
                    .collect::<Vec<u8>>()
            });
            match (disassemble(&data), wine) {
                (None, w) => {
                    declined += 1;
                    if let Some(w) = w {
                        eprintln!(
                            "DECLINED {}",
                            String::from_utf8_lossy(&w).replace('\n', " | ")
                        );
                    }
                }
                (Some(ours), Some(w)) if ours == w => same += 1,
                (Some(ours), w) => {
                    differ += 1;
                    eprintln!("DIFF {path}");
                    let w = String::from_utf8_lossy(w.as_deref().unwrap_or(b"(wine failed)"))
                        .into_owned();
                    let o = String::from_utf8_lossy(&ours).into_owned();
                    for (a, b) in o.lines().zip(w.lines()).filter(|(a, b)| a != b).take(3) {
                        eprintln!("  ours: {a}\n  wine: {b}");
                    }
                }
            }
        }
        eprintln!("disasm vs wine: same {same}, declined {declined}, differ {differ}");
        assert_eq!(differ, 0);
    }
}

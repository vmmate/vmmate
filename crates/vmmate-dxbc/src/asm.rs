//! Hand assembly of Shader Model 4/5 programs and DXBC containers (valid checksum), for
//! tests and fixtures: unit tests of the translator, Metal draw/dispatch tests and the
//! opcode coverage report build their shaders with this instead of shipping blobs.
//!
//! Token layouts follow the D3D10/11 tokenized program format (d3d11TokenizedProgramFormat.hpp):
//! opcode token = opcode (bits 0-10), controls (11-23), length (24-30), extended (31);
//! operand token = component count (0-1), selection mode (2-3), mask/swizzle/select
//! (4-11), register type (12-19), index dimension (20-21), index representations
//! (22-30), extended (31).

use crate::ShaderKind;
use crate::opcodes::{OPCODES, reg};

/// One operand, already encoded as tokens.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Opnd(pub Vec<u32>);

/// One register index: immediate, or immediate + relative register (`[r0.x + imm]`).
#[derive(Clone, Debug)]
pub enum Idx {
    Imm(u32),
    Rel(u32, Opnd),
}

fn swizzle_bits(swz: &str) -> u32 {
    let lane = |c: u8| match c {
        b'x' | b'r' => 0,
        b'y' | b'g' => 1,
        b'z' | b'b' => 2,
        _ => 3,
    };
    let b = swz.as_bytes();
    let at = |i: usize| lane(*b.get(i).or(b.last()).unwrap_or(&b'x'));
    at(0) | at(1) << 2 | at(2) << 4 | at(3) << 6
}

fn mask_bits(mask: &str) -> u32 {
    mask.bytes()
        .map(|c| match c {
            b'x' => 1,
            b'y' => 2,
            b'z' => 4,
            b'w' => 8,
            _ => 0,
        })
        .fold(0, |a, b| a | b)
}

impl Opnd {
    /// Generic constructor: `comps` 0, 1 or 4; `sel` = (mode, bits) for 4-component
    /// operands (0 mask, 1 swizzle, 2 select-1).
    pub fn new(ty: u32, comps: u32, sel: (u32, u32), idx: &[Idx]) -> Self {
        let n = match comps {
            0 => 0,
            1 => 1,
            _ => 2,
        };
        let mut t = n | (sel.0 << 2) | (sel.1 << 4) | (ty << 12) | ((idx.len() as u32) << 20);
        let mut tail = Vec::new();
        for (d, i) in idx.iter().enumerate() {
            match i {
                Idx::Imm(v) => tail.push(*v),
                Idx::Rel(v, r) => {
                    let rep = if *v == 0 { 2 } else { 3 };
                    t |= rep << (22 + 3 * d);
                    if *v != 0 {
                        tail.push(*v);
                    }
                    tail.extend_from_slice(&r.0);
                }
            }
        }
        let mut w = vec![t];
        w.extend(tail);
        Opnd(w)
    }

    /// 4-component destination with a write mask such as "xyzw" or "xz".
    pub fn dst(ty: u32, idx: &[u32], mask: &str) -> Self {
        Self::new(ty, 4, (0, mask_bits(mask)), &imm_idx(idx))
    }

    /// 4-component source with a swizzle ("xyzw", "yxwz"; shorter strings repeat their
    /// last lane, so "x" = "xxxx").
    pub fn src(ty: u32, idx: &[u32], swz: &str) -> Self {
        Self::new(ty, 4, (1, swizzle_bits(swz)), &imm_idx(idx))
    }

    /// Single-component select source (`r0.y` in conditionals, indices).
    pub fn sel1(ty: u32, idx: &[u32], lane: &str) -> Self {
        Self::new(ty, 4, (2, swizzle_bits(lane) & 3), &imm_idx(idx))
    }

    /// 0-component operand (samplers, resources in declarations).
    pub fn bare(ty: u32, idx: &[u32]) -> Self {
        Self::new(ty, 0, (0, 0), &imm_idx(idx))
    }

    /// 1-component register operand (no selection; e.g. oDepth, vCoverage).
    pub fn scalar(ty: u32, idx: &[u32]) -> Self {
        Self::new(ty, 1, (0, 0), &imm_idx(idx))
    }

    /// 4-component immediate (raw 32-bit words).
    pub fn imm(v: [u32; 4]) -> Self {
        let mut w = vec![2 | (reg::IMMEDIATE32 << 12)];
        w.extend(v);
        Opnd(w)
    }

    /// 4-component float immediate.
    pub fn immf(v: [f32; 4]) -> Self {
        Self::imm(v.map(f32::to_bits))
    }

    /// 1-component immediate (replicated on read).
    pub fn imm1(v: u32) -> Self {
        Opnd(vec![1 | (reg::IMMEDIATE32 << 12), v])
    }

    fn modifier(mut self, m: u32) -> Self {
        self.0[0] |= 1 << 31;
        self.0.insert(1, 1 | (m << 6));
        self
    }

    /// Negate source modifier.
    pub fn negate(self) -> Self {
        self.modifier(1)
    }

    /// Absolute value source modifier.
    pub fn abs(self) -> Self {
        self.modifier(2)
    }
}

fn imm_idx(idx: &[u32]) -> Vec<Idx> {
    idx.iter().map(|i| Idx::Imm(*i)).collect()
}

/// Shorthands for the common register files.
pub fn r(i: u32, mask: &str) -> Opnd {
    Opnd::dst(reg::TEMP, &[i], mask)
}
pub fn rs(i: u32, swz: &str) -> Opnd {
    Opnd::src(reg::TEMP, &[i], swz)
}
pub fn o(i: u32, mask: &str) -> Opnd {
    Opnd::dst(reg::OUTPUT, &[i], mask)
}
pub fn v(i: u32, swz: &str) -> Opnd {
    Opnd::src(reg::INPUT, &[i], swz)
}
pub fn cb(n: u32, i: u32, swz: &str) -> Opnd {
    Opnd::src(reg::CONSTANT_BUFFER, &[n, i], swz)
}
pub fn t(n: u32, swz: &str) -> Opnd {
    Opnd::src(reg::RESOURCE, &[n], swz)
}
pub fn s(n: u32) -> Opnd {
    Opnd::bare(reg::SAMPLER, &[n])
}
pub fn u(n: u32, mask: &str) -> Opnd {
    Opnd::dst(reg::UNORDERED_ACCESS_VIEW, &[n], mask)
}
pub fn g(n: u32, mask: &str) -> Opnd {
    Opnd::dst(reg::THREAD_GROUP_SHARED_MEMORY, &[n], mask)
}

/// A program under construction.
pub struct Asm {
    words: Vec<u32>,
}

fn opcode(name: &str) -> u32 {
    OPCODES
        .iter()
        .find(|o| o.name == name)
        .unwrap_or_else(|| panic!("unknown opcode {name}"))
        .code
}

impl Asm {
    pub fn new(kind: ShaderKind, major: u32, minor: u32) -> Self {
        let k = match kind {
            ShaderKind::Pixel => 0,
            ShaderKind::Vertex => 1,
            ShaderKind::Geometry => 2,
            ShaderKind::Hull => 3,
            ShaderKind::Domain => 4,
            ShaderKind::Compute => 5,
            ShaderKind::Other(o) => o,
        };
        Asm {
            words: vec![(k << 16) | (major << 4) | minor, 0],
        }
    }

    /// Instruction or declaration `name` with control bits (bits 11-23 of the opcode
    /// token, e.g. 4 = saturate, 0x80 = test-nonzero), extended tokens, operands and
    /// trailing raw words. The length is computed.
    pub fn full(
        &mut self,
        name: &str,
        controls: u32,
        ext: &[u32],
        ops: &[Opnd],
        raw: &[u32],
    ) -> &mut Self {
        let len = 1 + ext.len() + ops.iter().map(|o| o.0.len()).sum::<usize>() + raw.len();
        let mut tok = opcode(name) | (controls << 11) | ((len as u32) << 24);
        if !ext.is_empty() {
            tok |= 1 << 31;
        }
        self.words.push(tok);
        for (i, e) in ext.iter().enumerate() {
            let more = if i + 1 < ext.len() { 1 << 31 } else { 0 };
            self.words.push(e | more);
        }
        for o in ops {
            self.words.extend_from_slice(&o.0);
        }
        self.words.extend_from_slice(raw);
        self
    }

    pub fn ins(&mut self, name: &str, ops: &[Opnd]) -> &mut Self {
        self.full(name, 0, &[], ops, &[])
    }

    /// Instruction with control bits.
    pub fn insc(&mut self, name: &str, controls: u32, ops: &[Opnd]) -> &mut Self {
        self.full(name, controls, &[], ops, &[])
    }

    /// Immediate constant buffer (custom data class 3).
    pub fn icb(&mut self, data: &[u32]) -> &mut Self {
        self.words.push(0x35 | (3 << 11));
        self.words.push(2 + data.len() as u32);
        self.words.extend_from_slice(data);
        self
    }

    /// The program chunk payload.
    pub fn program(&self) -> Vec<u8> {
        let mut w = self.words.clone();
        w[1] = w.len() as u32;
        w.iter().flat_map(|x| x.to_le_bytes()).collect()
    }
}

/// One signature element: semantic, semantic index, system value (D3D_NAME), component
/// type (1 uint, 2 sint, 3 float), register, mask.
#[derive(Clone, Copy, Debug)]
pub struct Sig<'a>(pub &'a str, pub u32, pub u32, pub u32, pub u32, pub u8);

impl<'a> Sig<'a> {
    /// A float element.
    pub fn f(name: &'a str, index: u32, sv: u32, reg: u32, mask: u8) -> Self {
        Sig(name, index, sv, 3, reg, mask)
    }
}

/// ISGN/OSGN chunk payload (24-byte elements).
pub fn signature(elems: &[Sig<'_>]) -> Vec<u8> {
    let mut w: Vec<u32> = vec![elems.len() as u32, 8];
    let mut names = Vec::new();
    let names_base = 8 + 24 * elems.len();
    for &Sig(name, index, sv, ty, reg, mask) in elems {
        let off = (names_base + names.len()) as u32;
        w.extend([
            off,
            index,
            sv,
            ty,
            reg,
            u32::from(mask) | (u32::from(mask) << 8),
        ]);
        names.extend_from_slice(name.as_bytes());
        names.push(0);
    }
    while names.len() % 4 != 0 {
        names.push(0xab);
    }
    let mut out: Vec<u8> = w.iter().flat_map(|x| x.to_le_bytes()).collect();
    out.extend(names);
    out
}

/// A DXBC container with a valid checksum.
pub fn container(chunks: &[(&[u8; 4], Vec<u8>)]) -> Vec<u8> {
    let header = 32 + 4 * chunks.len();
    let mut out = vec![0u8; header];
    out[0..4].copy_from_slice(b"DXBC");
    out[20..24].copy_from_slice(&1u32.to_le_bytes());
    out[28..32].copy_from_slice(&(chunks.len() as u32).to_le_bytes());
    for (i, (tag, data)) in chunks.iter().enumerate() {
        let off = out.len() as u32;
        out[32 + 4 * i..36 + 4 * i].copy_from_slice(&off.to_le_bytes());
        out.extend_from_slice(*tag);
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(data);
    }
    let total = out.len() as u32;
    out[24..28].copy_from_slice(&total.to_le_bytes());
    let sum = crate::checksum::dxbc(&out[20..]);
    out[4..20].copy_from_slice(&sum);
    out
}

/// A complete shader: input and output signatures plus the program (SHEX for SM5,
/// SHDR for SM4).
pub fn shader(ins: &[Sig<'_>], outs: &[Sig<'_>], prog: &Asm) -> Vec<u8> {
    let tag: &[u8; 4] = if (prog.words[0] >> 4) & 0xf >= 5 {
        b"SHEX"
    } else {
        b"SHDR"
    };
    container(&[
        (b"ISGN", signature(ins)),
        (b"OSGN", signature(outs)),
        (tag, prog.program()),
    ])
}

/// D3D_NAME values used by signatures.
pub mod sv {
    pub const POSITION: u32 = 1;
    pub const CLIP_DISTANCE: u32 = 2;
    pub const CULL_DISTANCE: u32 = 3;
    pub const RENDER_TARGET_ARRAY_INDEX: u32 = 4;
    pub const VIEWPORT_ARRAY_INDEX: u32 = 5;
    pub const VERTEX_ID: u32 = 6;
    pub const PRIMITIVE_ID: u32 = 7;
    pub const INSTANCE_ID: u32 = 8;
    pub const IS_FRONT_FACE: u32 = 9;
    pub const SAMPLE_INDEX: u32 = 10;
    pub const TARGET: u32 = 64;
    pub const DEPTH: u32 = 65;
    pub const COVERAGE: u32 = 66;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::program::{Select, decode};

    #[test]
    fn assembled_program_matches_the_hand_encoded_reference() {
        // Same program as program::tests::hand_assembled_mad_with_negated_swizzled_source_decodes
        let mut a = Asm::new(ShaderKind::Vertex, 4, 0);
        a.ins(
            "mad",
            &[
                r(0, "xyzw"),
                v(0, "yxwz").negate(),
                cb(0, 1, "x"),
                Opnd::immf([1.0, 2.0, 3.0, 4.0]),
            ],
        )
        .ins("ret", &[]);
        let words: Vec<u32> = a
            .program()
            .as_chunks::<4>()
            .0
            .iter()
            .map(|c| u32::from_le_bytes(*c))
            .collect();
        assert_eq!(
            words,
            [
                0x0001_0040,
                17,
                0x0e00_0032,
                0x0010_00f2,
                0,
                0x8010_1b16,
                0x0000_0041,
                0,
                0x0020_8006,
                0,
                1,
                0x0000_4002,
                0x3f80_0000,
                0x4000_0000,
                0x4040_0000,
                0x4080_0000,
                0x0100_003e,
            ]
        );
        let ins = decode(&a.program()).unwrap();
        assert_eq!(ins[0].operands[1].select, Select::Swizzle([1, 0, 3, 2]));
    }

    #[test]
    fn relative_indices_and_icb_decode() {
        let mut a = Asm::new(ShaderKind::Pixel, 5, 0);
        a.icb(&[1, 2, 3, 4]).ins(
            "mov",
            &[
                r(0, "xyzw"),
                Opnd::new(
                    reg::CONSTANT_BUFFER,
                    4,
                    (1, swizzle_bits("xyzw")),
                    &[Idx::Imm(2), Idx::Rel(3, Opnd::sel1(reg::TEMP, &[1], "y"))],
                ),
            ],
        );
        let ins = decode(&a.program()).unwrap();
        assert_eq!(ins[0].raw, vec![1, 2, 3, 4]);
        let src = &ins[1].operands[1];
        assert_eq!(src.indices[0].imm, 2);
        assert_eq!(src.indices[1].imm, 3);
        assert!(src.indices[1].rel.is_some());
    }
}

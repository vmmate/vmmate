//! Shader Model 4/5 program decoding: opcode tokens, extended tokens and operands into a
//! small IR. Every instruction encodes its own length, so the decoder checks it consumed
//! exactly that many tokens: any misread operand fails loudly instead of desynchronising.

use crate::opcodes::{self, Form, OpInfo, reg};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DecodeError {
    Truncated {
        at: usize,
    },
    UnknownOpcode {
        at: usize,
        code: u32,
    },
    ZeroLength {
        at: usize,
    },
    LengthMismatch {
        at: usize,
        op: &'static str,
        declared: usize,
        consumed: usize,
    },
    BadOperand {
        at: usize,
        why: &'static str,
    },
}

impl std::fmt::Display for DecodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}

impl std::error::Error for DecodeError {}

/// Component selection of a 4-component operand.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Select {
    /// No components (e.g. samplers) or a 1-component register.
    None,
    /// Write mask (destinations), bit i = component i.
    Mask(u8),
    /// Read swizzle (sources): component index for x, y, z, w.
    Swizzle([u8; 4]),
    /// Single component select.
    Select1(u8),
}

/// One register index: immediate part plus optional relative (register) part.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Index {
    pub imm: u64,
    pub rel: Option<Box<Operand>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Operand {
    pub ty: u32,
    /// 0, 1 or 4 components.
    pub components: u8,
    pub select: Select,
    pub indices: Vec<Index>,
    /// 0 none, 1 negate, 2 abs, 3 abs + negate.
    pub modifier: u8,
    pub min_precision: u8,
    pub nonuniform: bool,
    /// Immediate values (IMMCONST / IMMCONST64), raw 32-bit words.
    pub imm: Vec<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Instruction {
    pub op: &'static OpInfo,
    /// Opcode-specific control bits (token bits 11..23).
    pub controls: u32,
    pub saturate: bool,
    /// Extended opcode tokens (sample offsets, resource dimension / return type).
    pub ext: Vec<u32>,
    pub operands: Vec<Operand>,
    /// Non-operand payload words (declaration values, custom data).
    pub raw: Vec<u32>,
    /// Token offset in the program (for diagnostics).
    pub at: usize,
}

struct Reader<'a> {
    t: &'a [u32],
    pos: usize,
    end: usize,
}

impl Reader<'_> {
    fn next(&mut self) -> Result<u32, DecodeError> {
        if self.pos >= self.end {
            return Err(DecodeError::Truncated { at: self.pos });
        }
        self.pos += 1;
        Ok(self.t[self.pos - 1])
    }

    fn operand(&mut self) -> Result<Operand, DecodeError> {
        let at = self.pos;
        let tok = self.next()?;
        let (components, select) = match tok & 3 {
            0 => (0, Select::None),
            1 => (1, Select::None),
            2 => {
                let sel = match (tok >> 2) & 3 {
                    0 => Select::Mask(((tok >> 4) & 0xf) as u8),
                    1 => {
                        let s = (tok >> 4) & 0xff;
                        Select::Swizzle([
                            (s & 3) as u8,
                            ((s >> 2) & 3) as u8,
                            ((s >> 4) & 3) as u8,
                            ((s >> 6) & 3) as u8,
                        ])
                    }
                    2 => Select::Select1(((tok >> 4) & 3) as u8),
                    _ => {
                        return Err(DecodeError::BadOperand {
                            at,
                            why: "selection mode",
                        });
                    }
                };
                (4, sel)
            }
            _ => {
                return Err(DecodeError::BadOperand {
                    at,
                    why: "N-component operands",
                });
            }
        };
        let ty = (tok >> 12) & 0xff;
        let dims = ((tok >> 20) & 3) as usize;
        let mut op = Operand {
            ty,
            components,
            select,
            indices: Vec::with_capacity(dims),
            modifier: 0,
            min_precision: 0,
            nonuniform: false,
            imm: Vec::new(),
        };
        let mut ext = tok;
        while ext >> 31 != 0 {
            ext = self.next()?;
            if ext & 0x3f == 1 {
                op.modifier = ((ext >> 6) & 0xff) as u8;
                op.min_precision = ((ext >> 14) & 7) as u8;
                op.nonuniform = (ext >> 17) & 1 != 0;
            }
        }
        if ty == reg::IMMEDIATE32 || ty == reg::IMMEDIATE64 {
            let n = match components {
                1 => 1 + usize::from(ty == reg::IMMEDIATE64),
                4 => 4,
                _ => {
                    return Err(DecodeError::BadOperand {
                        at,
                        why: "immediate width",
                    });
                }
            };
            for _ in 0..n {
                op.imm.push(self.next()?);
            }
        }
        for d in 0..dims {
            let rep = (tok >> (22 + 3 * d)) & 7;
            let imm = match rep {
                0 | 3 => u64::from(self.next()?),
                1 | 4 => {
                    let hi = u64::from(self.next()?);
                    let lo = u64::from(self.next()?);
                    (hi << 32) | lo
                }
                2 => 0,
                _ => {
                    return Err(DecodeError::BadOperand {
                        at,
                        why: "index representation",
                    });
                }
            };
            let rel = if matches!(rep, 2..=4) {
                Some(Box::new(self.operand()?))
            } else {
                None
            };
            op.indices.push(Index { imm, rel });
        }
        Ok(op)
    }
}

/// Decode a program chunk (SHDR/SHEX) into instructions.
pub fn decode(program: &[u8]) -> Result<Vec<Instruction>, DecodeError> {
    let words: Vec<u32> = program
        .as_chunks::<4>()
        .0
        .iter()
        .map(|c| u32::from_le_bytes(*c))
        .collect();
    let total = words.get(1).copied().unwrap_or(0) as usize;
    let end = total.min(words.len());
    let mut r = Reader {
        t: &words,
        pos: 2,
        end,
    };
    let mut out = Vec::new();
    while r.pos < end {
        let at = r.pos;
        let tok = r.next()?;
        let code = tok & 0x7ff;
        let op = opcodes::lookup(code).ok_or(DecodeError::UnknownOpcode { at, code })?;
        let len = if op.form == Form::CustomData {
            r.next()? as usize // custom data: length in the next token
        } else {
            ((tok >> 24) & 0x7f) as usize
        };
        if len == 0 {
            return Err(DecodeError::ZeroLength { at });
        }
        // checked: a custom-data length is a whole token, so on 32-bit targets (the i686 D3D
        // DLL) `at + len` can wrap
        let ins_end = at
            .checked_add(len)
            .filter(|&e| e <= end)
            .ok_or(DecodeError::Truncated { at })?;
        let mut ins = Instruction {
            op,
            controls: (tok >> 11) & 0x1fff,
            saturate: (tok >> 13) & 1 != 0,
            ext: Vec::new(),
            operands: Vec::new(),
            raw: Vec::new(),
            at,
        };
        let mut sub = Reader {
            t: &words,
            pos: r.pos,
            end: ins_end,
        };
        if op.form == Form::CustomData {
            while sub.pos < ins_end {
                ins.raw.push(sub.next()?);
            }
        } else {
            let mut e = tok;
            while e >> 31 != 0 {
                e = sub.next()?;
                ins.ext.push(e);
            }
            for _ in 0..(op.dst + op.src) {
                ins.operands.push(sub.operand()?);
            }
            while sub.pos < ins_end {
                ins.raw.push(sub.next()?);
            }
        }
        let consumed = sub.pos - at;
        if consumed != len {
            return Err(DecodeError::LengthMismatch {
                at,
                op: op.name,
                declared: len,
                consumed,
            });
        }
        r.pos = ins_end;
        out.push(ins);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Container;

    /// A custom-data block whose length token is near u32::MAX: `at + len` wrapped on i686
    /// (an overflow panic in debug builds, a wrong error in release; found in an i686
    /// fuzz pass). Truncated on every target.
    #[test]
    fn huge_custom_data_length_is_truncated() {
        for len in [0xffff_ffffu32, 0xffff_fffe, 0x8000_0000, 5] {
            let words = [0x0005_0040u32, 4, 0x35, len];
            let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
            assert_eq!(
                decode(&bytes).map(|v| v.len()),
                Err(DecodeError::Truncated { at: 2 }),
                "length {len:#x}"
            );
        }
    }

    #[test]
    fn every_corpus_program_decodes_exactly() {
        let corpus = crate::tests::corpus();
        if corpus.is_empty() {
            eprintln!("no DXBC corpus present; skipped");
            return;
        }
        let (mut programs, mut instructions) = (0, 0);
        let mut seen = std::collections::BTreeMap::<&str, usize>::new();
        for (path, bytes) in &corpus {
            let c = Container::parse(bytes).unwrap();
            let Some(p) = c.program() else { continue };
            let ins = decode(p).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
            assert!(!ins.is_empty());
            assert_eq!(
                ins.last().unwrap().op.name,
                "ret",
                "{}: program must end with ret",
                path.display()
            );
            programs += 1;
            instructions += ins.len();
            for i in &ins {
                *seen.entry(i.op.name).or_default() += 1;
            }
        }
        eprintln!(
            "{programs} programs, {instructions} instructions, {} distinct opcodes: {seen:?}",
            seen.len()
        );
    }

    #[test]
    fn hand_assembled_mad_with_negated_swizzled_source_decodes() {
        // vs_4_0: mad r0.xyzw, -v0.yxwz, cb0[1].xxxx, l(1.0, 2.0, 3.0, 4.0); ret
        let words: [u32; 17] = [
            0x0001_0040, // vs_4_0
            17,          // program length in tokens, header included
            0x0e00_0032, // mad, 14 tokens
            0x0010_00f2, // r0, 4 comps, mask .xyzw, 1D imm index
            0,           //   [0]
            0x8010_1b16, // v0, swizzle .yxwz, 1D index, extended
            0x0000_0041, //   ext: modifier, negate
            0,           //   [0]
            0x0020_8006, // cb, swizzle .xxxx, 2D index
            0,           //   [0]
            1,           //   [1]
            0x0000_4002, // immediate, 4 comps
            0x3f80_0000,
            0x4000_0000,
            0x4040_0000,
            0x4080_0000,
            0x0100_003e, // ret
        ];
        let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        let ins = decode(&bytes).unwrap();
        assert_eq!(ins.len(), 2);
        let mad = &ins[0];
        assert_eq!(mad.op.name, "mad");
        assert_eq!(mad.operands.len(), 4);
        assert_eq!(mad.operands[0].select, Select::Mask(0xf));
        assert_eq!(mad.operands[1].ty, reg::INPUT);
        assert_eq!(mad.operands[1].select, Select::Swizzle([1, 0, 3, 2]));
        assert_eq!(mad.operands[1].modifier, 1);
        assert_eq!(mad.operands[2].ty, reg::CONSTANT_BUFFER);
        assert_eq!(
            mad.operands[2]
                .indices
                .iter()
                .map(|i| i.imm)
                .collect::<Vec<_>>(),
            vec![0, 1]
        );
        assert_eq!(
            mad.operands[3].imm,
            vec![0x3f80_0000, 0x4000_0000, 0x4040_0000, 0x4080_0000]
        );
        assert_eq!(ins[1].op.name, "ret");
    }

    #[test]
    fn length_mismatch_is_an_error_not_a_desync() {
        // mov r0.x, r1.x declared as length 4 but operands need 5 tokens.
        let w: [u32; 8] = [
            0x0001_0040,
            8,
            0x0400_0036,
            0x0010_0012,
            0,
            0x0010_0006,
            1,
            0x0100_003e,
        ];
        let bytes: Vec<u8> = w.iter().flat_map(|x| x.to_le_bytes()).collect();
        assert!(matches!(
            decode(&bytes),
            Err(DecodeError::Truncated { .. } | DecodeError::LengthMismatch { .. })
        ));
    }

    #[test]
    fn custom_data_length_near_u32_max_is_truncated() {
        // customdata with a length token of u32::MAX: `at + len` overflowed a 32-bit usize
        // (i686 fuzz, DC1), so the check is a checked add.
        let w: [u32; 5] = [0x0001_0040, 5, 0x0000_0035, u32::MAX, 0];
        let bytes: Vec<u8> = w.iter().flat_map(|x| x.to_le_bytes()).collect();
        assert!(matches!(
            decode(&bytes),
            Err(DecodeError::Truncated { at: 2 })
        ));
    }
}

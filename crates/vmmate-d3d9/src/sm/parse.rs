//! Token stream -> [`Program`]: instructions with decoded parameters. Every read is
//! bounds-checked; a malformed stream is an [`Error::Malformed`], never a panic.
//!
//! SM2+ instructions carry their length, which is checked against the parameters read
//! (an address token follows a relatively addressed parameter). SM1 instructions have no
//! length: their parameter counts come from [`token::counts`], and `vs_1_1` relative
//! addressing (`c[a0.x + n]`) has no address token.

use super::Error;
use super::token::{self, op, rt};

/// Hard cap on instructions (D3D9 allows at most 32768 instruction slots in ps/vs_3_0).
pub(crate) const MAX_INSTRUCTIONS: usize = 1 << 16;

/// A register: type ([`rt`]) and number.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Reg {
    pub ty: u8,
    pub num: u32,
}

/// Relative addressing: `[reg.comp + n]` (`a0.x`, `aL`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Rel {
    pub reg: Reg,
    pub comp: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Src {
    pub reg: Reg,
    pub rel: Option<Rel>,
    pub swz: [u8; 4],
    pub modi: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Dst {
    pub reg: Reg,
    pub rel: Option<Rel>,
    pub mask: u8,
    pub sat: bool,
    pub centroid: bool,
    /// ps_1_x result shift: 1..3 = x2, x4, x8; -1..-3 = d2, d4, d8.
    pub shift: i8,
}

/// A `dcl`: usage, usage index and sampler texture type ([`token::tex`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Dcl {
    pub usage: u8,
    pub index: u8,
    pub tex: u8,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Ins {
    pub op: u16,
    /// Controls (bits 16-23 of the instruction token).
    pub ctrl: u8,
    pub coissue: bool,
    pub dst: Option<Dst>,
    pub pred: Option<Src>,
    pub src: Vec<Src>,
    pub dcl: Option<Dcl>,
    /// def / defi / defb values.
    pub imm: [u32; 4],
}

/// A parsed D3D9 shader.
#[derive(Clone, Debug, PartialEq)]
pub struct Program {
    pub(crate) vertex: bool,
    pub(crate) major: u8,
    pub(crate) minor: u8,
    pub(crate) ins: Vec<Ins>,
}

impl Program {
    /// A vertex shader (else a pixel shader).
    pub fn is_vertex(&self) -> bool {
        self.vertex
    }

    /// Shader model (major, minor); minor 1 is `_2_x`.
    pub fn version(&self) -> (u8, u8) {
        (self.major, self.minor)
    }

    /// Number of instructions (excluding comments and the end token).
    pub fn len(&self) -> usize {
        self.ins.len()
    }

    pub fn is_empty(&self) -> bool {
        self.ins.is_empty()
    }
}

fn malformed<T>(m: impl Into<String>) -> Result<T, Error> {
    Err(Error::Malformed(m.into()))
}

/// Decode the version token: (vertex, major, minor).
pub(crate) fn version(tok: u32) -> Result<(bool, u8, u8), Error> {
    let vertex = match tok >> 16 {
        0xfffe => true,
        0xffff => false,
        _ => return malformed(format!("bad version token {tok:#010x}")),
    };
    let (major, minor) = ((tok >> 8) as u8, tok as u8);
    let ok = if vertex {
        matches!((major, minor), (1, 0) | (1, 1) | (2, 0) | (2, 1) | (3, 0))
    } else {
        matches!((major, minor), (1, 0..=4) | (2, 0) | (2, 1) | (3, 0))
    };
    if !ok {
        let kind = if vertex { "vs" } else { "ps" };
        return Err(Error::Unsupported(format!(
            "shader model {kind}_{major}_{minor}"
        )));
    }
    Ok((vertex, major, minor))
}

struct Reader<'a> {
    t: &'a [u32],
    pos: usize,
    end: usize,
    vertex: bool,
    major: u8,
}

impl Reader<'_> {
    fn next(&mut self) -> Result<u32, Error> {
        if self.pos >= self.end {
            return malformed("instruction runs past its end");
        }
        let v = self.t[self.pos];
        self.pos += 1;
        Ok(v)
    }

    fn reg(tok: u32) -> Reg {
        Reg {
            ty: (((tok >> 28) & 7) | ((tok >> 8) & 0x18)) as u8,
            num: tok & 0x7ff,
        }
    }

    fn param(&mut self) -> Result<u32, Error> {
        let t = self.next()?;
        if t & 0x8000_0000 == 0 {
            return malformed(format!("parameter token {t:#010x} lacks bit 31"));
        }
        Ok(t)
    }

    /// Relative address of a parameter with bit 13 set.
    fn rel(&mut self, tok: u32) -> Result<Option<Rel>, Error> {
        if tok & (1 << 13) == 0 {
            return Ok(None);
        }
        if self.major < 2 {
            // vs_1_1: always a0.x, no token
            if !self.vertex {
                return malformed("relative addressing in a ps_1_x shader");
            }
            return Ok(Some(Rel {
                reg: Reg {
                    ty: rt::ADDR,
                    num: 0,
                },
                comp: 0,
            }));
        }
        let a = self.param()?;
        let reg = Self::reg(a);
        if !matches!(reg.ty, rt::ADDR | rt::LOOP)
            || reg.num != 0
            || (reg.ty == rt::ADDR && !self.vertex)
        {
            return malformed(format!("bad relative address register {a:#010x}"));
        }
        Ok(Some(Rel {
            reg,
            comp: ((a >> 16) & 3) as u8,
        }))
    }

    fn src(&mut self) -> Result<Src, Error> {
        let t = self.param()?;
        let s = (t >> 16) & 0xff;
        Ok(Src {
            reg: Self::reg(t),
            rel: self.rel(t)?,
            swz: [0, 2, 4, 6].map(|i| ((s >> i) & 3) as u8),
            modi: ((t >> 24) & 0xf) as u8,
        })
    }

    fn dst(&mut self) -> Result<Dst, Error> {
        let t = self.param()?;
        Ok(Self::dst_of(t, self.rel(t)?))
    }

    fn dst_of(t: u32, rel: Option<Rel>) -> Dst {
        let m = (t >> 20) & 0xf;
        let s = ((t >> 24) & 0xf) as u8;
        Dst {
            reg: Self::reg(t),
            rel,
            mask: ((t >> 16) & 0xf) as u8,
            sat: m & 1 != 0,
            centroid: m & 4 != 0,
            shift: ((s << 4) as i8) >> 4,
        }
    }
}

/// Parse a complete token stream (version token .. end token; trailing tokens after the
/// end token are ignored).
pub fn parse(tokens: &[u32]) -> Result<Program, Error> {
    let Some(&v) = tokens.first() else {
        return malformed("empty shader");
    };
    let (vertex, major, minor) = version(v)?;
    let mut ins = Vec::new();
    let mut i = 1;
    loop {
        let Some(&tok) = tokens.get(i) else {
            return malformed("no end token");
        };
        let opcode = tok as u16;
        if tok == 0x0000_ffff {
            break;
        }
        if opcode == op::COMMENT {
            let n = ((tok >> 16) & 0x7fff) as usize;
            i = i
                .checked_add(1 + n)
                .filter(|&e| e <= tokens.len())
                .ok_or_else(|| Error::Malformed("comment runs past the end".into()))?;
            continue;
        }
        if tok & 0x8000_0000 != 0 {
            return malformed(format!("expected an instruction token, got {tok:#010x}"));
        }
        if ins.len() >= MAX_INSTRUCTIONS {
            return Err(Error::Unsupported(format!(
                "more than {MAX_INSTRUCTIONS} instructions"
            )));
        }
        let (ndst, nsrc) = token::counts(opcode, vertex, major, minor).ok_or_else(|| {
            Error::Malformed(format!(
                "opcode {opcode:#x} ({}) not valid in {}_{major}_{minor}",
                token::name(opcode),
                if vertex { "vs" } else { "ps" }
            ))
        })?;
        let start = i + 1;
        let end = if major >= 2 {
            let len = ((tok >> 24) & 0xf) as usize;
            if start + len > tokens.len() {
                return malformed("instruction runs past the end of the shader");
            }
            start + len
        } else {
            tokens.len()
        };
        let mut r = Reader {
            t: tokens,
            pos: start,
            end,
            vertex,
            major,
        };
        let mut x = Ins {
            op: opcode,
            ctrl: (tok >> 16) as u8,
            coissue: tok & (1 << 30) != 0,
            dst: None,
            pred: None,
            src: Vec::new(),
            dcl: None,
            imm: [0; 4],
        };
        let predicated = tok & (1 << 28) != 0;
        match opcode {
            op::DCL => {
                let u = r.param()?;
                let d = r.param()?;
                x.dcl = Some(Dcl {
                    usage: (u & 0x1f) as u8,
                    index: ((u >> 16) & 0xf) as u8,
                    tex: ((u >> 27) & 0xf) as u8,
                });
                x.dst = Some(Reader::dst_of(d, None));
            }
            op::DEF | op::DEFI | op::DEFB => {
                x.dst = Some(r.dst()?);
                let n = if opcode == op::DEFB { 1 } else { 4 };
                for k in 0..n {
                    x.imm[k] = r.next()?;
                }
            }
            _ => {
                if ndst > 0 {
                    x.dst = Some(r.dst()?);
                }
                if predicated {
                    if major < 2 {
                        return malformed("predication in a 1_x shader");
                    }
                    x.pred = Some(r.src()?);
                }
                if major >= 2 {
                    // the length decides the source count (sincos/sgn vary by version)
                    while r.pos < end {
                        if x.src.len() >= 4 {
                            return malformed("more than 4 sources");
                        }
                        x.src.push(r.src()?);
                    }
                } else {
                    for _ in 0..nsrc {
                        x.src.push(r.src()?);
                    }
                }
                if x.src.len() != usize::from(nsrc) {
                    return malformed(format!(
                        "{} with {} sources (expected {nsrc})",
                        token::name(opcode),
                        x.src.len()
                    ));
                }
            }
        }
        if major >= 2 && r.pos != end {
            return malformed(format!(
                "{} length {} but {} tokens of parameters",
                token::name(opcode),
                end - start,
                r.pos - start
            ));
        }
        // FG-6e: crs and sincos must write a temporary register (MS); a vertex shader whose crs
        // or sincos names oD1 is refused at CreateVertexShader (crs: WIN, run 18; sincos:
        // NEEDS-SOURCE, retained)
        if vertex
            && matches!(opcode, op::CRS | op::SINCOS)
            && x.dst
                .is_some_and(|d| d.reg.ty == rt::ATTROUT && d.reg.num == 1)
        {
            return malformed(format!("{} writes oD1", token::name(opcode)));
        }
        i = r.pos;
        ins.push(x);
    }
    check_constants(vertex, major, minor, &ins)?;
    Ok(Program {
        vertex,
        major,
        minor,
        ins,
    })
}

/// The constant registers a shader version has (D3D9 refuses a shader that names another): vertex
/// shaders c0..c255, i0..i15, b0..b15; ps_1_x c0..c7; ps_2_0 c0..c31 without integer or boolean
/// constants; ps_2_x c0..c31, i0..i15, b0..b15; ps_3_0 c0..c223, i0..i15, b0..b15 (Windows;
/// d3d9-tables.md section R). A relatively addressed constant is checked by its base index.
fn check_constants(vertex: bool, major: u8, minor: u8, ins: &[Ins]) -> Result<(), Error> {
    let (floats, ints) = match (vertex, major, minor) {
        (true, _, _) => (256u32, 16u32),
        (false, 1, _) => (8, 0),
        (false, 2, 0) => (32, 0),
        (false, 2, _) => (32, 16),
        _ => (224, 16),
    };
    let regs = ins.iter().flat_map(|x| {
        x.dst
            .iter()
            .map(|d| d.reg)
            .chain(x.src.iter().map(|s| s.reg))
            .chain(x.pred.iter().map(|s| s.reg))
    });
    for r in regs {
        let limit = match r.ty {
            rt::CONST => floats,
            rt::CONST2 => floats.saturating_sub(2048),
            rt::CONST3 => floats.saturating_sub(4096),
            rt::CONST4 => floats.saturating_sub(6144),
            rt::CONSTINT | rt::CONSTBOOL => ints,
            _ => continue,
        };
        if r.num >= limit {
            return malformed(format!(
                "constant register type {} index {} past the version's {limit}",
                r.ty, r.num
            ));
        }
    }
    Ok(())
}

/// Token count of the shader at `read(0..)` up to and including the end token, without
/// reading past it; None if malformed or longer than `max` tokens.
pub fn measure(read: impl Fn(usize) -> u32, max: usize) -> Option<usize> {
    if max == 0 {
        return None;
    }
    let (vertex, major, minor) = version(read(0)).ok()?;
    let mut i = 1usize;
    loop {
        if i >= max {
            return None;
        }
        let tok = read(i);
        if tok == 0x0000_ffff {
            return Some(i + 1);
        }
        let opcode = tok as u16;
        if opcode == op::COMMENT {
            i = i.checked_add(1 + ((tok >> 16) & 0x7fff) as usize)?;
            continue;
        }
        if tok & 0x8000_0000 != 0 {
            return None;
        }
        if major >= 2 {
            i += 1 + ((tok >> 24) & 0xf) as usize;
            continue;
        }
        let (ndst, nsrc) = token::counts(opcode, vertex, major, minor)?;
        let params = match opcode {
            op::DCL => 2,
            op::DEF | op::DEFI => 5,
            op::DEFB => 2,
            _ => usize::from(ndst) + usize::from(nsrc),
        };
        i += 1 + params;
    }
}

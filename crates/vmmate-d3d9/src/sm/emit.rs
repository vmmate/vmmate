//! A small value model over [`vmmate_dxbc::asm`]: sources ([`S`]) carry a register (or
//! an immediate), a swizzle and the neg/abs modifiers DXBC encodes natively, so the
//! translator can re-swizzle and negate them freely before they become operand tokens;
//! destinations ([`D`]) carry a write mask. Immediates fold swizzles and modifiers at
//! translation time.

use vmmate_dxbc::ShaderKind;
use vmmate_dxbc::asm::{Asm, Idx, Opnd, Sig, container, signature};
use vmmate_dxbc::opcodes::reg;

pub(super) const XYZW: [u8; 4] = [0, 1, 2, 3];

#[derive(Clone, Debug)]
pub(super) enum Base {
    Reg(u32, Vec<Idx>),
    Imm([u32; 4]),
}

/// A source value: `base.swz` with optional `-` / `abs()`.
#[derive(Clone, Debug)]
pub(super) struct S {
    pub base: Base,
    pub swz: [u8; 4],
    pub neg: bool,
    pub abs: bool,
}

impl S {
    pub fn reg(ty: u32, idx: Vec<Idx>) -> S {
        S {
            base: Base::Reg(ty, idx),
            swz: XYZW,
            neg: false,
            abs: false,
        }
    }

    pub fn temp(t: u32) -> S {
        S::reg(reg::TEMP, vec![Idx::Imm(t)])
    }

    pub fn input(n: u32) -> S {
        S::reg(reg::INPUT, vec![Idx::Imm(n)])
    }

    pub fn cb(slot: u32, n: u32) -> S {
        S::reg(reg::CONSTANT_BUFFER, vec![Idx::Imm(slot), Idx::Imm(n)])
    }

    pub fn u4(v: [u32; 4]) -> S {
        S {
            base: Base::Imm(v),
            swz: XYZW,
            neg: false,
            abs: false,
        }
    }

    pub fn f4(v: [f32; 4]) -> S {
        S::u4(v.map(f32::to_bits))
    }

    pub fn f(v: f32) -> S {
        S::f4([v; 4])
    }

    pub fn u(v: u32) -> S {
        S::u4([v; 4])
    }

    /// Compose a swizzle: lane i reads this value's lane `s[i]`.
    pub fn swz(mut self, s: [u8; 4]) -> S {
        let o = self.swz;
        self.swz = s.map(|c| o[usize::from(c & 3)]);
        self
    }

    /// Replicate lane `c`.
    pub fn lane(self, c: u8) -> S {
        self.swz([c; 4])
    }

    pub fn neg(mut self) -> S {
        self.neg = !self.neg;
        self
    }

    pub fn abs(mut self) -> S {
        self.abs = true;
        self.neg = false;
        self
    }

    /// The immediate's values after swizzle and modifiers (floats), if an immediate.
    pub fn imm_f(&self) -> Option<[f32; 4]> {
        match &self.base {
            Base::Imm(v) => Some(self.swz.map(|c| {
                let mut x = f32::from_bits(v[usize::from(c & 3)]);
                if self.abs {
                    x = x.abs();
                }
                if self.neg {
                    x = -x;
                }
                x
            })),
            Base::Reg(..) => None,
        }
    }

    pub fn opnd(&self) -> Opnd {
        match &self.base {
            Base::Imm(v) => {
                let mut w = self.swz.map(|c| v[usize::from(c & 3)]);
                for x in &mut w {
                    if self.abs {
                        *x &= 0x7fff_ffff;
                    }
                    if self.neg {
                        *x ^= 0x8000_0000;
                    }
                }
                Opnd::imm(w)
            }
            Base::Reg(ty, idx) => {
                let bits = self
                    .swz
                    .iter()
                    .enumerate()
                    .fold(0, |a, (i, &c)| a | u32::from(c & 3) << (2 * i));
                let mut o = Opnd::new(*ty, 4, (1, bits), idx);
                let m = match (self.neg, self.abs) {
                    (false, false) => 0,
                    (true, false) => 1,
                    (false, true) => 2,
                    (true, true) => 3,
                };
                if m != 0 {
                    o.0[0] |= 1 << 31;
                    o.0.insert(1, 1 | (m << 6));
                }
                o
            }
        }
    }
}

/// A destination: register and write mask (a scalar register for oDepth).
#[derive(Clone, Debug)]
pub(super) struct D {
    pub ty: u32,
    pub idx: Vec<Idx>,
    pub mask: u8,
}

impl D {
    pub fn temp(t: u32, mask: u8) -> D {
        D {
            ty: reg::TEMP,
            idx: vec![Idx::Imm(t)],
            mask,
        }
    }

    pub fn out(n: u32, mask: u8) -> D {
        D {
            ty: reg::OUTPUT,
            idx: vec![Idx::Imm(n)],
            mask,
        }
    }

    pub fn depth() -> D {
        D {
            ty: reg::OUTPUT_DEPTH,
            idx: Vec::new(),
            mask: 1,
        }
    }

    /// The same register as a source (identity swizzle).
    pub fn src(&self) -> S {
        S::reg(self.ty, self.idx.clone())
    }

    pub fn opnd(&self) -> Opnd {
        if self.ty == reg::OUTPUT_DEPTH {
            Opnd::new(reg::OUTPUT_DEPTH, 1, (0, 0), &[])
        } else {
            Opnd::new(self.ty, 4, (0, u32::from(self.mask)), &self.idx)
        }
    }
}

/// Control bits of an instruction: saturate.
pub(super) const SAT: u32 = 4;
/// Control bits of if / breakc / discard: test nonzero.
pub(super) const NZ: u32 = 0x80;

/// The program body under construction.
pub(super) struct Em {
    pub a: Asm,
    pub count: usize,
}

impl Em {
    pub fn new(kind: ShaderKind) -> Em {
        Em {
            a: Asm::new(kind, 5, 0),
            count: 0,
        }
    }

    pub fn raw(&mut self, name: &str, controls: u32, ops: &[Opnd]) {
        self.count += 1;
        self.a.insc(name, controls, ops);
    }

    pub fn op(&mut self, name: &str, d: &D, s: &[&S]) {
        self.op_sat(name, false, d, s);
    }

    pub fn op_sat(&mut self, name: &str, sat: bool, d: &D, s: &[&S]) {
        if d.mask == 0 {
            return;
        }
        let mut ops = Vec::with_capacity(1 + s.len());
        ops.push(d.opnd());
        ops.extend(s.iter().map(|x| x.opnd()));
        self.raw(name, if sat { SAT } else { 0 }, &ops);
    }

    pub fn mov(&mut self, d: &D, s: &S) {
        self.op("mov", d, &[s]);
    }
}

/// The SM5 container: declarations, then the body, with the signatures.
pub(super) fn container_of(decls: &Asm, body: &Asm, ins: &[Sig<'_>], outs: &[Sig<'_>]) -> Vec<u8> {
    let mut prog = decls.program();
    let b = body.program();
    prog.extend_from_slice(b.get(8..).unwrap_or(&[]));
    let len = (prog.len() / 4) as u32;
    prog[4..8].copy_from_slice(&len.to_le_bytes());
    container(&[
        (b"ISGN", signature(ins)),
        (b"OSGN", signature(outs)),
        (b"SHEX", prog),
    ])
}

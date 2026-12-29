//! ps_1_0..ps_1_4 texture-addressing instructions.
//!
//! In ps_1_0..1_3 a `t#` register is both the texture coordinate set and the
//! destination of the stage's texture op; VMMate keeps `t#` in temps initialised from
//! TEXCOORD# (the coordinate instructions read TEXCOORD# directly). The sampler of a
//! texture op is the destination's register number, its dimension comes from
//! [`crate::abi::PsVariant::sampler_dims`]. `texm3x2*` / `texm3x3*` accumulate their
//! rows in a temp; bump mapping (`texbem`, `texbeml`, `bem`) reads the per-stage matrix
//! and luminance from `ps_vmm::BUMP_MATRIX` / `BUMP_LUMINANCE`.
//!
//! ps_1_4 `texld`/`texcrd` take their coordinates from a source (`t#` = TEXCOORD#, or an
//! `r#` in phase 2) with the `_dz`/`_dw` projective modifiers.

use super::emit::{D, S};
use super::parse::Ins;
use super::token::{op, rt, sm as smod};
use super::translate::{R, Sample, Tr, dst_of, malformed, src_of, unsupported};
use crate::abi::ps_vmm;

impl Tr<'_> {
    /// The destination register number of a texture op (its stage / sampler).
    fn stage(&self, i: &Ins) -> R<u32> {
        let d = dst_of(i)?;
        if d.reg.num >= 8 {
            return malformed(format!("texture stage {}", d.reg.num));
        }
        Ok(d.reg.num)
    }

    /// Sample stage `n`'s texture at `coord` (2D: .xy; cube / volume: .xyz).
    fn sample1(&mut self, n: u32, coord: &S) -> R<S> {
        self.sample(n, coord, [0, 1, 2, 3], Sample::Auto)
    }

    /// dot(TEXCOORDn.xyz, src.xyz) into lane `row` of the matrix accumulator.
    fn mrow(&mut self, i: &Ins, n: u32, row: u8) -> R<()> {
        let s = self.arg(i, 0)?;
        let tc = self.texcoord(n)?;
        self.em.op("dp3", &D::temp(self.tm, 1 << row), &[&tc, &s]);
        Ok(())
    }

    /// Reflect the eye vector `e` (lanes xyz) about the accumulated normal and sample
    /// stage `n`: R = 2 N (N.E) / (N.N) - E.
    fn reflect_sample(&mut self, i: &Ins, n: u32, e: &S) -> R<()> {
        let nrm = S::temp(self.tm);
        let q = self.tmp();
        let qs = S::temp(q);
        self.em.op("dp3", &D::temp(q, 1), &[&nrm, e]);
        self.em.op("dp3", &D::temp(q, 2), &[&nrm, &nrm]);
        self.em.op("add", &D::temp(q, 1), &[&qs, &qs]);
        self.em.op(
            "div",
            &D::temp(q, 1),
            &[&qs.clone().lane(0), &qs.clone().lane(1)],
        );
        let r = self.tmp();
        self.em.op(
            "mad",
            &D::temp(r, 0b0111),
            &[&nrm, &qs.lane(0), &e.clone().neg()],
        );
        let v = self.sample1(n, &S::temp(r))?;
        self.tm_rows.clear();
        self.store(i, v)
    }

    /// The ps_1_4 coordinate source of texld/texcrd with `_dz`/`_dw` projection.
    fn coord14(&mut self, i: &Ins) -> R<S> {
        let s = *src_of(i, 0)?;
        let v = self.src(&s)?;
        Ok(match s.modi {
            smod::DZ => self.calc("div", &[&v, &v.clone().lane(2)]),
            smod::DW => self.calc("div", &[&v, &v.clone().lane(3)]),
            _ => v,
        })
    }

    pub(super) fn ps1(&mut self, i: &Ins) -> R<()> {
        let v14 = self.minor >= 4;
        match i.op {
            op::TEXCOORD if v14 => {
                let c = self.coord14(i)?;
                self.store(i, c)
            }
            op::TEXCOORD => {
                let n = self.stage(i)?;
                let tc = self.texcoord(n)?;
                let r = self.tmp();
                self.em.op_sat("mov", true, &D::temp(r, 0b0111), &[&tc]);
                self.em.mov(&D::temp(r, 0b1000), &S::f(1.0));
                self.store(i, S::temp(r))
            }
            op::TEX if v14 => {
                let n = dst_of(i)?.reg.num;
                if n >= 8 {
                    return malformed(format!("texld r{n}"));
                }
                let c = self.coord14(i)?;
                let v = self.sample1(n, &c)?;
                self.store(i, v)
            }
            op::TEX => {
                let n = self.stage(i)?;
                let mut tc = self.texcoord(n)?;
                // D3DTTFF_PROJECTED on the stage: a projective lookup (coordinates / w); an
                // element that is 0 stays 0, so 0 / 0 gives 0 (TT-12f, TT-12g)
                if self.psv.projected & (1 << n) != 0 {
                    let q = self.calc("div", &[&tc, &tc.clone().lane(3)]);
                    let zero = self.calc("eq", &[&tc, &S::f(0.0)]);
                    tc = self.calc("movc", &[&zero, &S::f(0.0), &q]);
                }
                let v = self.sample1(n, &tc)?;
                self.store(i, v)
            }
            op::TEXKILL => {
                let d = *dst_of(i)?;
                let v = if self.ps13() {
                    self.texcoord(d.reg.num)?
                } else {
                    let s = super::parse::Src {
                        reg: d.reg,
                        rel: None,
                        swz: [0, 1, 2, 3],
                        modi: 0,
                    };
                    self.src(&s)?
                };
                // 1.x compares xyz only
                let t = self.tmp();
                let ts = S::temp(t);
                self.em.op("lt", &D::temp(t, 0b0111), &[&v, &S::f(0.0)]);
                self.em.op(
                    "or",
                    &D::temp(t, 1),
                    &[&ts.clone().lane(0), &ts.clone().lane(1)],
                );
                self.em.op(
                    "or",
                    &D::temp(t, 1),
                    &[&ts.clone().lane(0), &ts.clone().lane(2)],
                );
                self.em
                    .raw("discard", super::emit::NZ, &[ts.lane(0).opnd()]);
                Ok(())
            }
            op::TEXBEM | op::TEXBEML => {
                let n = self.stage(i)?;
                let s = self.arg(i, 0)?;
                let tc = self.texcoord(n)?;
                let m = self.vmm(ps_vmm::BUMP_MATRIX + n);
                let c = self.tmp();
                let cd = D::temp(c, 0b0011);
                self.em.mov(&D::temp(c, 0b1100), &tc);
                self.em
                    .op("mad", &cd, &[&m.clone(), &s.clone().lane(0), &tc]);
                self.em.op(
                    "mad",
                    &cd,
                    &[&m.swz([2, 3, 2, 3]), &s.clone().lane(1), &S::temp(c)],
                );
                let mut v = self.sample1(n, &S::temp(c))?;
                if i.op == op::TEXBEML {
                    let l = self.vmm(ps_vmm::BUMP_LUMINANCE + n);
                    let f = self.calc("mad", &[&s.lane(2), &l.clone().lane(0), &l.lane(1)]);
                    v = self.calc("mul", &[&v, &f]);
                }
                self.store(i, v)
            }
            op::TEXREG2AR | op::TEXREG2GB | op::TEXREG2RGB => {
                let n = self.stage(i)?;
                let s = self.arg(i, 0)?;
                let c = match i.op {
                    op::TEXREG2AR => s.swz([3, 0, 0, 0]),
                    op::TEXREG2GB => s.swz([1, 2, 2, 2]),
                    _ => s,
                };
                let v = self.sample1(n, &c)?;
                self.store(i, v)
            }
            op::TEXM3X2PAD => {
                let n = self.stage(i)?;
                self.mrow(i, n, 0)
            }
            op::TEXM3X3PAD => {
                let n = self.stage(i)?;
                if self.tm_rows.len() >= 2 {
                    self.tm_rows.clear();
                }
                let row = self.tm_rows.len() as u8;
                self.mrow(i, n, row)?;
                self.tm_rows.push(n);
                Ok(())
            }
            op::TEXM3X2TEX => {
                let n = self.stage(i)?;
                self.mrow(i, n, 1)?;
                let v = self.sample1(n, &S::temp(self.tm))?;
                self.store(i, v)
            }
            op::TEXM3X2DEPTH => {
                let n = self.stage(i)?;
                self.mrow(i, n, 1)?;
                let m = S::temp(self.tm);
                let q = self.tmp();
                let qs = S::temp(q);
                self.em.op(
                    "div",
                    &D::temp(q, 1),
                    &[&m.clone().lane(0), &m.clone().lane(1)],
                );
                self.em.op_sat("mov", true, &D::temp(q, 1), &[&qs]);
                self.em.op("eq", &D::temp(q, 2), &[&m.lane(1), &S::f(0.0)]);
                self.em.op(
                    "movc",
                    &D::temp(q, 1),
                    &[&qs.clone().lane(1), &S::f(1.0), &qs],
                );
                self.depth = true;
                self.em.mov(&D::depth(), &qs.lane(0));
                Ok(())
            }
            op::TEXM3X3TEX | op::TEXM3X3 | op::TEXM3X3SPEC | op::TEXM3X3VSPEC => {
                let n = self.stage(i)?;
                self.mrow(i, n, 2)?;
                let m = S::temp(self.tm);
                match i.op {
                    op::TEXM3X3TEX => {
                        self.tm_rows.clear();
                        let v = self.sample1(n, &m)?;
                        self.store(i, v)
                    }
                    op::TEXM3X3 => {
                        self.tm_rows.clear();
                        let r = self.tmp();
                        self.em.mov(&D::temp(r, 0b0111), &m);
                        self.em.mov(&D::temp(r, 0b1000), &S::f(1.0));
                        self.store(i, S::temp(r))
                    }
                    op::TEXM3X3SPEC => {
                        let e = self.arg(i, 1)?;
                        self.reflect_sample(i, n, &e)
                    }
                    _ => {
                        let rows = self.tm_rows.clone();
                        if rows.len() != 2 {
                            return malformed("texm3x3vspec without two texm3x3pad rows");
                        }
                        let e = self.tmp();
                        for (k, r) in rows.iter().chain([n].iter()).enumerate() {
                            let tc = self.texcoord(*r)?;
                            self.em.mov(&D::temp(e, 1 << k), &tc.lane(3));
                        }
                        self.reflect_sample(i, n, &S::temp(e))
                    }
                }
            }
            op::TEXDP3TEX | op::TEXDP3 => {
                let n = self.stage(i)?;
                let s = self.arg(i, 0)?;
                let tc = self.texcoord(n)?;
                let r = self.tmp();
                self.em.op("dp3", &D::temp(r, 1), &[&tc, &s]);
                if i.op == op::TEXDP3 {
                    return self.store(i, S::temp(r).lane(0));
                }
                self.em.mov(&D::temp(r, 0b1110), &S::f(0.0));
                let v = self.sample1(n, &S::temp(r))?;
                self.store(i, v)
            }
            op::TEXDEPTH => {
                let d = *dst_of(i)?;
                if d.reg.ty != rt::TEMP {
                    return malformed("texdepth of a non-temp register");
                }
                let r = S::temp(d.reg.num.min(31));
                let q = self.tmp();
                let qs = S::temp(q);
                self.em
                    .op("min", &D::temp(q, 2), &[&r.clone().lane(1), &S::f(1.0)]);
                self.em
                    .op("div", &D::temp(q, 1), &[&r.lane(0), &qs.clone().lane(1)]);
                self.depth = true;
                self.em.op_sat("mov", true, &D::depth(), &[&qs.lane(0)]);
                Ok(())
            }
            op::BEM => {
                let d = *dst_of(i)?;
                let n = d.reg.num;
                if n >= 8 {
                    return malformed(format!("bem stage {n}"));
                }
                let a = self.arg(i, 0)?;
                let b = self.arg(i, 1)?;
                let m = self.vmm(ps_vmm::BUMP_MATRIX + n);
                let r = self.tmp();
                let rd = D::temp(r, 0b0011);
                self.em
                    .op("mad", &rd, &[&m.clone(), &b.clone().lane(0), &a]);
                self.em
                    .op("mad", &rd, &[&m.swz([2, 3, 2, 3]), &b.lane(1), &S::temp(r)]);
                let mut dd = d;
                dd.mask &= 0b0011;
                self.store_to(i, &dd, S::temp(r))
            }
            _ => unsupported(format!("ps_1_x instruction {}", super::token::name(i.op))),
        }
    }
}

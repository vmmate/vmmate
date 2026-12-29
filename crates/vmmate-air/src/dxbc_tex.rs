//! Textures, samplers and SRV buffers of DXBC compute shaders (BET-SHADER stage C2).
//!
//! The binding table is the MSL translator's (vmmate-dxbc msl::ShaderResources): SRV t# at
//! texture(slot), typed UAV u# at texture(slot) with the access the MSL kernel declares,
//! sampler s# at sampler(slot), and raw/structured SRVs read as device buffers
//! (MslOpt::SRVBUF) with their byte sizes in the UAV sizes array. Every instruction follows the
//! MSL path's semantics (msl/resource.rs and msl/memory.rs): 1D textures are 2D with height 1,
//! array slices of samples are rounded and clamped, texture loads and typed UAV accesses are
//! bounds-checked (out of range reads give 0, writes are dropped), and a depth texture sampled
//! without comparison reads (d, 0, 0, 1).
//!
//! Intrinsic names, argument lists and attributes are the AIR forms of the same MSL
//! operations (metal3.1).

use super::*;
use crate::air::TexAccess;
use crate::ir::EnumAttr::{
    self, ArgMemOnly, Convergent, InaccessibleMemOnly, MustProgress, NoUnwind, ReadOnly, WillReturn,
};
use vmmate_dxbc::msl::{ComponentType, TextureKind};

const SAMPLE: &[EnumAttr] = &[ArgMemOnly, Convergent, NoUnwind, ReadOnly, WillReturn];
const READ: &[EnumAttr] = &[ArgMemOnly, NoUnwind, ReadOnly, WillReturn];
const WRITE: &[EnumAttr] = &[ArgMemOnly, NoUnwind, WillReturn];
const FENCE: &[EnumAttr] = &[NoUnwind, WillReturn];
const READ_SAMPLER: &[EnumAttr] = &[InaccessibleMemOnly, NoUnwind, ReadOnly, WillReturn];
const ATOMIC: &[EnumAttr] = &[MustProgress, NoUnwind, WillReturn];
/// memory_order_relaxed and the texture scope of texture atomics.
const ORDER_RELAXED: u32 = 0;
const SCOPE_TEXTURE: u32 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Shape {
    Buffer,
    D1,
    D1Array,
    D2,
    D2Array,
    D3,
    Cube,
    CubeArray,
}

impl Shape {
    /// None for multisampled views and raw/structured buffers.
    pub(super) fn of(k: TextureKind) -> Option<Shape> {
        Some(match k {
            TextureKind::Buffer => Shape::Buffer,
            TextureKind::Texture1D => Shape::D1,
            TextureKind::Texture1DArray => Shape::D1Array,
            TextureKind::Texture2D => Shape::D2,
            TextureKind::Texture2DArray => Shape::D2Array,
            TextureKind::Texture3D => Shape::D3,
            TextureKind::TextureCube => Shape::Cube,
            TextureKind::TextureCubeArray => Shape::CubeArray,
            _ => return None,
        })
    }

    /// Position components D3D addresses with (an array slice follows them).
    fn n(self) -> usize {
        match self {
            Shape::Buffer | Shape::D1 | Shape::D1Array => 1,
            Shape::D2 | Shape::D2Array => 2,
            _ => 3,
        }
    }

    fn array(self) -> bool {
        matches!(self, Shape::D1Array | Shape::D2Array | Shape::CubeArray)
    }

    fn cube(self) -> bool {
        matches!(self, Shape::Cube | Shape::CubeArray)
    }

    fn one_d(self) -> bool {
        matches!(self, Shape::D1 | Shape::D1Array)
    }

    /// Metal position components (1D textures are 2D).
    fn metal_n(self) -> usize {
        match self {
            Shape::Buffer => 1,
            Shape::D3 | Shape::Cube | Shape::CubeArray => 3,
            _ => 2,
        }
    }

    /// (MSL type, AIR intrinsic stem).
    fn names(self, depth: bool) -> (&'static str, &'static str) {
        match (self, depth) {
            (Shape::Buffer, _) => ("texture_buffer", "texture_buffer_1d"),
            (Shape::D1 | Shape::D2, false) => ("texture2d", "texture_2d"),
            (Shape::D1 | Shape::D2, true) => ("depth2d", "depth_2d"),
            (Shape::D1Array | Shape::D2Array, false) => ("texture2d_array", "texture_2d_array"),
            (Shape::D1Array | Shape::D2Array, true) => ("depth2d_array", "depth_2d_array"),
            (Shape::D3, _) => ("texture3d", "texture_3d"),
            (Shape::Cube, false) => ("texturecube", "texture_cube"),
            (Shape::Cube, true) => ("depthcube", "depth_cube"),
            (Shape::CubeArray, false) => ("texturecube_array", "texture_cube_array"),
            (Shape::CubeArray, true) => ("depthcube_array", "depth_cube_array"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Comp {
    F,
    U,
    I,
}

impl Comp {
    pub(super) fn of(c: ComponentType) -> Comp {
        match c {
            ComponentType::Float => Comp::F,
            ComponentType::Uint => Comp::U,
            ComponentType::Sint => Comp::I,
        }
    }

    fn msl(self) -> &'static str {
        match self {
            Comp::F => "float",
            Comp::U => "uint",
            Comp::I => "int",
        }
    }

    fn suffix(self) -> &'static str {
        match self {
            Comp::F => ".v4f32",
            Comp::U => ".u.v4i32",
            Comp::I => ".s.v4i32",
        }
    }
}

/// A texture kernel argument.
#[derive(Debug, Clone, Copy)]
pub(super) struct Tex {
    pub arg: u32,
    pub shape: Shape,
    pub depth: bool,
    pub comp: Comp,
    pub access: TexAccess,
}

impl Tex {
    pub(super) fn kernel_arg(&self, m: &mut Module, name: String, location: u32) -> KernelArg {
        let (msl, stem) = self.shape.names(self.depth);
        let comp = if self.depth { "float" } else { self.comp.msl() };
        KernelArg::Texture {
            name,
            handle: m.opaque(&format!("struct._{stem}_t")),
            type_name: format!("{msl}<{comp}, {}>", self.access.msl()),
            access: self.access,
            location,
        }
    }

    fn stem(&self) -> &'static str {
        self.shape.names(self.depth).1
    }

    pub(super) fn is_buffer(&self) -> bool {
        self.shape == Shape::Buffer
    }

    /// Results are floats (a depth texture reads floats whatever its declared type).
    fn float(&self) -> bool {
        self.depth || self.comp == Comp::F
    }
}

/// Immediate texel offsets (aoffimmi extended token), sign-extended 4-bit values.
fn imm_offset(i: &Instruction) -> [i32; 3] {
    i.ext
        .iter()
        .find(|e| *e & 0x3f == 1)
        .map(|e| {
            let s = |shift: u32| (((e >> shift) & 0xf) as i32) << 28 >> 28;
            [s(9), s(13), s(17)]
        })
        .unwrap_or([0; 3])
}

impl Tx<'_> {
    fn tcall(&mut self, name: &str, ret: TypeId, args: &[Value], attrs: &[EnumAttr]) -> Value {
        let params: Vec<TypeId> = args.iter().map(|a| self.b.ty_of(*a)).collect();
        let fty = self.b.m.function_type(ret, params, false);
        let f = self.b.m.declare(name, fty, AttrList::func(attrs));
        self.b.call(f, args, AttrList::default(), FastMath::NONE)
    }

    fn srv_tex(&self, o: &Operand) -> R<Tex> {
        let n = imm_index(o, 0)?;
        if o.ty != reg::RESOURCE {
            return unsupported("resource operand register type");
        }
        match self.tex.get(&n) {
            Some(t) => Ok(*t),
            None if self.srv_arg.contains_key(&n) => Err(Fallback::Refused(format!(
                "typed access to raw/structured t{n}"
            ))),
            None => unsupported("texture-buffer SRVs"),
        }
    }

    fn srv_tb(&self, n: u32) -> R<Tex> {
        match self.tex.get(&n) {
            Some(&t) if t.comp == Comp::U => Ok(t),
            Some(_) => unsupported("a raw/structured SRV texture buffer that is not uint"),
            None => Err(Fallback::Internal(format!("texture-buffer SRV t{n}"))),
        }
    }

    /// Words of raw/structured SRV t# bound as a texture_buffer<uint> (one uint per texel).
    pub(super) fn srv_tb_width(&mut self, n: u32) -> R<Value> {
        let t = self.srv_tb(n)?;
        Ok(self.query(&t, "width", None))
    }

    /// Word w of that SRV, as the MSL path's t#.read(w).x; the caller checks w against the width.
    pub(super) fn srv_tb_word(&mut self, n: u32, w: Value) -> R<Value> {
        let t = self.srv_tb(n)?;
        let mut args = self.read_head(&t);
        args.push(w);
        args.push(self.c32(t.access.code()));
        let ret = self.texel_ret(false);
        let name = format!("air.read_{}{}", t.stem(), t.comp.suffix());
        let r = self.tcall(&name, ret, &args, READ);
        Ok(self.unpack(r, false)[0])
    }

    /// o names a typed UAV (a texture or texture buffer, not raw or structured memory).
    pub(super) fn typed_uav_operand(&self, o: &Operand) -> bool {
        o.ty == reg::UNORDERED_ACCESS_VIEW
            && imm_index(o, 0).is_ok_and(|n| self.utex.contains_key(&n))
    }

    fn uav_tex(&self, o: &Operand) -> R<Tex> {
        let n = imm_index(o, 0)?;
        if o.ty != reg::UNORDERED_ACCESS_VIEW {
            return unsupported("typed UAV operand register type");
        }
        self.utex
            .get(&n)
            .copied()
            .ok_or_else(|| Fallback::Refused(format!("typed access to u{n}")))
    }

    fn sampler(&mut self, o: &Operand) -> R<Value> {
        let n = imm_index(o, 0)?;
        match self.samp.get(&n) {
            Some(&arg) => Ok(self.b.arg(arg)),
            None => Err(Fallback::Refused(format!("s{n} not declared"))),
        }
    }

    /// air.get_<what>_<stem>(t[, lod]).
    fn query(&mut self, t: &Tex, what: &str, lod: Option<Value>) -> Value {
        let mut args = vec![self.b.arg(t.arg)];
        args.extend(lod);
        let i32t = self.i32t;
        self.tcall(&format!("air.get_{what}_{}", t.stem()), i32t, &args, READ)
    }

    /// The leading arguments of a texture read: the handle, then on AIR 2.8+ the read sampler.
    fn read_head(&mut self, t: &Tex) -> Vec<Value> {
        let mut args = vec![self.b.arg(t.arg)];
        if self.read_sampler {
            let s = self.b.m.opaque("struct._sampler_t");
            let p = self.b.m.ptr(s, 2);
            args.push(self.tcall("air.get_read_sampler", p, &[], READ_SAMPLER));
        }
        args
    }

    /// The zero texel offset AIR 2.8+ reads take before the LOD.
    fn read_offset(&mut self, t: &Tex, args: &mut Vec<Value>) {
        if self.read_sampler {
            args.push(self.b.m.const_vec_i32(&[0; 3][..t.shape.metal_n()]));
        }
    }

    pub(super) fn vec_of(&mut self, elems: &[Value]) -> Value {
        let et = self.b.ty_of(elems[0]);
        let vt = self.b.m.vector(elems.len() as u32, et);
        let mut v = self.b.m.undef(vt);
        for (k, &e) in elems.iter().enumerate() {
            let ix = self.c32(k as u32);
            v = self.b.insert_element(v, e, ix);
        }
        v
    }

    fn ult(&mut self, a: Value, b: Value) -> Value {
        self.b.icmp(IntPred::Ult, a, b)
    }

    fn and_all(&mut self, conds: &[Value]) -> Value {
        let mut c = conds[0];
        for &x in &conds[1..] {
            c = self.b.and(c, x);
        }
        c
    }

    /// { <4 x T>, i8 } of a texel read.
    fn texel_ret(&mut self, float: bool) -> TypeId {
        let e = if float { self.f32t } else { self.i32t };
        let v = self.b.m.vector(4, e);
        let i8t = self.b.m.i8();
        self.b.m.struct_type(vec![v, i8t], false)
    }

    /// The four lanes of a texel read as i32 bits.
    fn unpack(&mut self, r: Value, float: bool) -> [Value; 4] {
        let v = self.b.extract_value(r, &[0]);
        let mut out = [self.c32(0); 4];
        for (k, o) in out.iter_mut().enumerate() {
            let ix = self.c32(k as u32);
            let x = self.b.extract_element(v, ix);
            *o = if float { self.bits_of(x) } else { x };
        }
        out
    }

    /// Write a fetched value through the resource operand's swizzle to the masked components.
    fn put(&mut self, i: &Instruction, res: &Operand, lanes: [Value; 4], float: bool) -> R<()> {
        let l = swizzle(res, lanes);
        let dst = operand(i, 0)?;
        for (c, &v) in l.iter().enumerate() {
            if dst_mask(dst) & (1 << c) == 0 {
                continue;
            }
            if float {
                let f = self.f_of(v);
                self.write_f(dst, c, f, i.saturate)?;
            } else {
                self.write(dst, c, v)?;
            }
        }
        Ok(())
    }

    /// Sample-style position and array slice: 1D gains y = 0.5, the slice is
    /// uint(clamp(rint(c), 0, array_size - 1)) as D3D rounds and clamps it.
    fn sample_pos(&mut self, t: &Tex, c: [Value; 4]) -> (Value, Option<Value>) {
        let pos = match t.shape.n() {
            1 => {
                let h = self.b.m.const_f32(0.5);
                self.vec_of(&[c[0], h])
            }
            2 => self.vec_of(&[c[0], c[1]]),
            _ => self.vec_of(&c[..3]),
        };
        if !t.shape.array() {
            return (pos, None);
        }
        let r = self.ff("air.fast_rint.f32", &[c[t.shape.n()]]);
        let size = self.query(t, "array_size", None);
        let one = self.c32(1);
        let last = self.b.sub(size, one);
        let last = self.ff("air.convert.f.f32.u.i32", &[last]);
        let zero = self.b.m.const_f32(0.0);
        let lo = self.ff("air.fast_fmax.f32", &[r, zero]);
        let cl = self.ff("air.fast_fmin.f32", &[lo, last]);
        let i32t = self.i32t;
        let s = self.intrin("air.convert.u.i32.f.f32", i32t, &[cl], true);
        (pos, Some(s))
    }

    fn offset_args(&mut self, t: &Tex, i: &Instruction, args: &mut Vec<Value>) -> R<()> {
        let off = imm_offset(i);
        if t.shape.cube() {
            if off != [0; 3] {
                return unsupported("texel offsets on cube textures");
            }
            return Ok(());
        }
        args.push(self.b.m.const_bool(true));
        args.push(self.b.m.const_vec_i32(&off[..t.shape.metal_n()]));
        Ok(())
    }

    /// sample_l and sample_c_lz (compute shaders have no derivatives, so the implicit-LOD
    /// forms stay on the MSL path).
    pub(super) fn sample(&mut self, i: &Instruction) -> R<()> {
        let compare = match i.op.name {
            "sample_l" => false,
            "sample_c_lz" => true,
            other => return unsupported(other),
        };
        let res = operand(i, 2)?;
        let t = self.srv_tex(res)?;
        if t.shape == Shape::Buffer {
            return Err(Fallback::Refused(format!("{} on a buffer", i.op.name)));
        }
        if compare && !t.depth {
            return unsupported("comparison on a non-depth texture");
        }
        let s = self.sampler(operand(i, 3)?)?;
        let c = self.src_f(operand(i, 1)?)?;
        let extra = self.src_f(operand(i, 4)?)?[0];
        let (pos, slice) = self.sample_pos(&t, c);
        let mut args = vec![self.b.arg(t.arg), s];
        if t.depth {
            args.push(self.c32(1));
        }
        args.push(pos);
        args.extend(slice);
        if compare {
            args.push(extra);
        }
        self.offset_args(&t, i, &mut args)?;
        args.push(self.b.m.const_bool(true));
        args.push(if compare {
            self.b.m.const_f32(0.0)
        } else {
            extra
        });
        args.push(self.b.m.const_f32(0.0));
        args.push(self.c32(0));
        let lanes = if t.depth {
            let f32t = self.f32t;
            let i8t = self.b.m.i8();
            let ret = self.b.m.struct_type(vec![f32t, i8t], false);
            let name = if compare {
                format!("air.sample_compare_{}.f32", t.stem())
            } else {
                format!("air.sample_{}.f32", t.stem())
            };
            let r = self.tcall(&name, ret, &args, SAMPLE);
            let d = self.b.extract_value(r, &[0]);
            let d = self.bits_of(d);
            if compare {
                [d; 4]
            } else {
                let zero = self.b.m.const_f32(0.0);
                let one = self.b.m.const_f32(1.0);
                let (z, o) = (self.bits_of(zero), self.bits_of(one));
                [d, z, z, o]
            }
        } else {
            let ret = self.texel_ret(t.float());
            let name = format!("air.sample_{}{}", t.stem(), t.comp.suffix());
            let r = self.tcall(&name, ret, &args, SAMPLE);
            self.unpack(r, t.float())
        };
        self.put(i, res, lanes, t.float())
    }

    /// gather4 on 2D, 2D array, cube and cube array float textures.
    pub(super) fn gather(&mut self, i: &Instruction) -> R<()> {
        if i.op.name != "gather4" {
            return unsupported(i.op.name);
        }
        let res = operand(i, 2)?;
        let t = self.srv_tex(res)?;
        if !matches!(
            t.shape,
            Shape::D2 | Shape::D2Array | Shape::Cube | Shape::CubeArray
        ) {
            return Err(Fallback::Refused(
                "gather4 on this resource dimension".into(),
            ));
        }
        if t.depth {
            return unsupported("gather4 on a depth texture");
        }
        if t.comp != Comp::F {
            return unsupported("gather4 on an integer texture");
        }
        let so = operand(i, 3)?;
        let channel = match so.select {
            Select::Swizzle(sw) => sw[0],
            Select::Select1(c) => c,
            _ => 0,
        };
        let s = self.sampler(so)?;
        let c = self.src_f(operand(i, 1)?)?;
        let (pos, slice) = self.sample_pos(&t, c);
        let mut args = vec![self.b.arg(t.arg), s, pos];
        args.extend(slice);
        self.offset_args(&t, i, &mut args)?;
        args.push(self.c32(u32::from(channel & 3)));
        args.push(self.c32(0));
        let ret = self.texel_ret(true);
        let r = self.tcall(&format!("air.gather_{}.v4f32", t.stem()), ret, &args, READ);
        let lanes = self.unpack(r, true);
        self.put(i, res, lanes, true)
    }

    /// ld, bounds-checked against the mip count and the mip's size (out of range reads 0).
    pub(super) fn load(&mut self, i: &Instruction) -> R<()> {
        if i.op.name != "ld" {
            return unsupported(i.op.name);
        }
        let res = operand(i, 2)?;
        let t = self.srv_tex(res)?;
        if t.depth {
            return unsupported("ld on a comparison-sampled texture");
        }
        if t.shape.cube() {
            return Err(Fallback::Refused("ld on a cube texture".into()));
        }
        let c = self.src_i(operand(i, 1)?)?;
        let off = imm_offset(i);
        let mut ci = c;
        for k in 0..3 {
            if off[k] != 0 {
                let o = self.c32(off[k] as u32);
                ci[k] = self.b.add(c[k], o);
            }
        }
        let mut args = self.read_head(&t);
        let access = self.c32(t.access.code());
        // MslOpt::HWLD (as the MSL translation was made): the GPU returns D3D's out-of-range
        // value itself, so the read takes the raw coordinates, slice and mip
        if self.hw {
            if t.shape == Shape::Buffer {
                args.extend([ci[0], access]);
            } else {
                let pos = match t.shape.n() {
                    1 => {
                        let z = self.c32(0);
                        self.vec_of(&[ci[0], z])
                    }
                    2 => self.vec_of(&ci[..2]),
                    _ => self.vec_of(&ci[..3]),
                };
                args.push(pos);
                if t.shape.array() {
                    args.push(ci[t.shape.n()]);
                }
                self.read_offset(&t, &mut args);
                args.extend([c[3], access]);
            }
            let float = t.float();
            let ret = self.texel_ret(float);
            let name = format!("air.read_{}{}", t.stem(), t.comp.suffix());
            let r = self.tcall(&name, ret, &args, READ);
            let lanes = self.unpack(r, float);
            return self.put(i, res, lanes, float);
        }
        // the guarded read's out-of-range value must carry the format's alpha default, which a
        // float texture's shader cannot know without a sample (the MSL path's clamp_to_zero
        // sample; AIR has no constant samplers)
        if t.shape != Shape::Buffer && t.float() {
            return Err(Fallback::Refused(
                "ld on a float texture without MslOpt::HWLD (alpha default)".into(),
            ));
        }
        let cond = if t.shape == Shape::Buffer {
            let w = self.query(&t, "width", None);
            let cond = self.ult(ci[0], w);
            let x = self.in_bounds(cond, ci[0]);
            args.extend([x, access]);
            cond
        } else {
            let mips = self.query(&t, "num_mip_levels", None);
            let lod_ok = self.ult(c[3], mips);
            let one = self.c32(1);
            let last = self.b.sub(mips, one);
            let l = self.b.select(lod_ok, c[3], last);
            let mut conds = vec![lod_ok];
            let w = self.query(&t, "width", Some(l));
            conds.push(self.ult(ci[0], w));
            if t.shape.n() >= 2 {
                let hh = self.query(&t, "height", Some(l));
                conds.push(self.ult(ci[1], hh));
            }
            if t.shape.n() == 3 {
                let d = self.query(&t, "depth", Some(l));
                conds.push(self.ult(ci[2], d));
            }
            if t.shape.array() {
                let n = self.query(&t, "array_size", None);
                conds.push(self.ult(ci[t.shape.n()], n));
            }
            let cond = self.and_all(&conds);
            for c in ci
                .iter_mut()
                .take(t.shape.n() + usize::from(t.shape.array()))
            {
                *c = self.in_bounds(cond, *c);
            }
            let pos = match t.shape.n() {
                1 => {
                    let z = self.c32(0);
                    self.vec_of(&[ci[0], z])
                }
                2 => self.vec_of(&ci[..2]),
                _ => self.vec_of(&ci[..3]),
            };
            args.push(pos);
            if t.shape.array() {
                args.push(ci[t.shape.n()]);
            }
            self.read_offset(&t, &mut args);
            args.push(l);
            args.push(access);
            cond
        };
        let lanes = self.guarded_read(&t, &args, cond)?;
        self.put(i, res, lanes, t.float())
    }

    /// An index or coordinate read under cond: itself, or 0 (in bounds of every bound
    /// resource) when cond fails and SPECLOAD reads unconditionally.
    fn in_bounds(&mut self, cond: Value, v: Value) -> Value {
        if !self.spec {
            return v;
        }
        let zero = self.c32(0);
        self.b.select(cond, v, zero)
    }

    /// air.read_* of t with args, issued only when cond holds (a branch with the same result as
    /// the MSL path's `cond ? t.read(...) : 0`); the texel's raw bits, 0 out of bounds. With
    /// SPECLOAD (args then hold in-bounds coordinates, see in_bounds) the read is unconditional
    /// and the zero is selected.
    fn guarded_read(&mut self, t: &Tex, args: &[Value], cond: Value) -> R<[Value; 4]> {
        let float = t.float();
        let ret = self.texel_ret(float);
        let name = format!("air.read_{}{}", t.stem(), t.comp.suffix());
        if self.spec {
            let r = self.tcall(&name, ret, args, READ);
            let lanes = self.unpack(r, float);
            let zero = self.c32(0);
            return Ok(lanes.map(|v| self.b.select(cond, v, zero)));
        }
        let from = self.cur();
        let (then, join) = (self.new_block(), self.new_block());
        self.b.cond_br(cond, then, join);
        self.goto(then);
        let r = self.tcall(&name, ret, args, READ);
        let lanes = self.unpack(r, float);
        let then_end = self.cur();
        self.b.br(join);
        self.goto(join);
        let (i32t, zero) = (self.i32t, self.c32(0));
        let mut out = [zero; 4];
        for (o, &v) in out.iter_mut().zip(&lanes) {
            let phi = self.b.phi(i32t);
            self.b.add_incoming(phi, v, then_end);
            self.b.add_incoming(phi, zero, from);
            *o = phi;
        }
        Ok(out)
    }

    /// In-bounds condition, position and array slice of a typed UAV access at uint4 c.
    fn uav_coord(&mut self, t: &Tex, c: [Value; 4]) -> (Value, Value, Option<Value>) {
        if t.shape == Shape::Buffer {
            let w = self.query(t, "width", None);
            return (self.ult(c[0], w), c[0], None);
        }
        let lod = self.c32(0);
        let w = self.query(t, "width", Some(lod));
        let mut conds = vec![self.ult(c[0], w)];
        let n = t.shape.n();
        if n >= 2 {
            let h = self.query(t, "height", Some(lod));
            conds.push(self.ult(c[1], h));
        }
        if n == 3 {
            let d = self.query(t, "depth", Some(lod));
            conds.push(self.ult(c[2], d));
        }
        let pos = match n {
            1 => {
                let z = self.c32(0);
                self.vec_of(&[c[0], z])
            }
            2 => self.vec_of(&c[..2]),
            _ => self.vec_of(&c[..3]),
        };
        let slice = t.shape.array().then(|| c[n]);
        if let Some(sl) = slice {
            let a = self.query(t, "array_size", None);
            conds.push(self.ult(sl, a));
        }
        (self.and_all(&conds), pos, slice)
    }

    /// An atomic on typed UAV u# at uint4 c, as the MSL path's u#.atomic_fetch_*(coord, v): only
    /// in bounds (0 otherwise), int and uint textures, min and max of the texture's signedness.
    /// The original value of the texel's first component.
    pub(super) fn typed_atomic(
        &mut self,
        o: &Operand,
        op: AtomicOp,
        c: [Value; 4],
        val: Value,
    ) -> R<Value> {
        let t = self.uav_tex(o)?;
        if t.shape.cube() {
            return Err(Fallback::Refused("typed UAV cube".into()));
        }
        let signed = match t.comp {
            Comp::F => return unsupported("atomics on a float typed UAV"),
            Comp::I => true,
            Comp::U => false,
        };
        let f = match op {
            AtomicOp::Add => "fetch_add",
            AtomicOp::And => "fetch_and",
            AtomicOp::Or => "fetch_or",
            AtomicOp::Xor => "fetch_xor",
            AtomicOp::Xchg => "exchange",
            AtomicOp::SMax | AtomicOp::SMin if !signed => {
                return unsupported("imax/imin on a uint typed UAV (signedness differs)");
            }
            AtomicOp::UMax | AtomicOp::UMin if signed => {
                return unsupported("umax/umin on an int typed UAV (signedness differs)");
            }
            AtomicOp::SMax | AtomicOp::UMax => "fetch_max",
            AtomicOp::SMin | AtomicOp::UMin => "fetch_min",
            AtomicOp::Sub => return unsupported("atomic sub on a typed UAV"),
        };
        let (cond, pos, slice) = self.uav_coord(&t, c);
        let h = self.b.arg(t.arg);
        let old = self.guarded(cond, |tx| {
            let v = tx.vec_of(&[val; 4]);
            let mut args = vec![h, pos];
            args.extend(slice);
            args.push(v);
            args.push(tx.c32(ORDER_RELAXED));
            args.push(tx.c32(SCOPE_TEXTURE));
            let i32t = tx.i32t;
            let v4 = tx.b.m.vector(4, i32t);
            let name = format!("air.atomic_{f}_explicit_{}{}", t.stem(), t.comp.suffix());
            let r = tx.tcall(&name, v4, &args, ATOMIC);
            let z = tx.c32(0);
            Ok(Some(tx.b.extract_element(r, z)))
        })?;
        old.ok_or_else(|| Fallback::Internal("typed atomic without a result".into()))
    }

    /// ld_uav_typed and store_uav_typed (a read-write texture is fenced after each write, as
    /// the MSL path does, so later reads in the thread see it).
    pub(super) fn uav_typed(&mut self, i: &Instruction) -> R<()> {
        let store = i.op.name == "store_uav_typed";
        let res = operand(i, if store { 0 } else { 2 })?;
        let t = self.uav_tex(res)?;
        if t.shape.cube() {
            return Err(Fallback::Refused("typed UAV cube".into()));
        }
        let c = self.src_i(operand(i, 1)?)?;
        let (cond, pos, slice) = self.uav_coord(&t, c);
        let h = self.b.arg(t.arg);
        let access = self.c32(t.access.code());
        let buffer = t.shape == Shape::Buffer;
        if store {
            let v = if t.float() {
                self.src_f(operand(i, 2)?)?
            } else {
                self.src_i(operand(i, 2)?)?
            };
            let val = self.vec_of(&v);
            self.guarded(cond, |tx| {
                let mut args = vec![h, pos];
                args.extend(slice);
                args.push(val);
                if !buffer {
                    args.push(tx.c32(0));
                }
                args.push(access);
                let void = tx.b.m.void();
                let name = format!("air.write_{}{}", t.stem(), t.comp.suffix());
                tx.tcall(&name, void, &args, WRITE);
                if t.access == TexAccess::ReadWrite {
                    tx.tcall(&format!("air.fence_{}", t.stem()), void, &[h], FENCE);
                }
                Ok(None)
            })?;
            return Ok(());
        }
        let (pos, slice) = if self.spec {
            let n = if buffer { 1 } else { t.shape.n().max(2) };
            let zero = self.b.m.const_vec_i32(&[0; 3][..n]);
            let pos = if buffer {
                self.in_bounds(cond, pos)
            } else {
                self.b.select(cond, pos, zero)
            };
            (pos, slice.map(|s| self.in_bounds(cond, s)))
        } else {
            (pos, slice)
        };
        let mut args = self.read_head(&t);
        args.push(pos);
        args.extend(slice);
        if !buffer {
            self.read_offset(&t, &mut args);
            args.push(self.c32(0));
        }
        args.push(access);
        let lanes = self.guarded_read(&t, &args, cond)?;
        self.put(i, res, lanes, t.float())
    }

    /// resinfo: (width, height, depth or array size, mip count) of a mip level, 0 for xyz
    /// past the last mip.
    pub(super) fn resinfo(&mut self, i: &Instruction) -> R<()> {
        let res = operand(i, 2)?;
        let (t, uav) = if res.ty == reg::UNORDERED_ACCESS_VIEW {
            (self.uav_tex(res)?, true)
        } else {
            (self.srv_tex(res)?, false)
        };
        if t.shape == Shape::Buffer {
            return Err(Fallback::Refused("resinfo on a buffer".into()));
        }
        let mip = self.src_i(operand(i, 1)?)?[0];
        let one = self.c32(1);
        let zero = self.c32(0);
        let mips = if uav {
            one
        } else {
            self.query(&t, "num_mip_levels", None)
        };
        let ok = self.ult(mip, mips);
        let lod = if uav {
            zero
        } else {
            let last = self.b.sub(mips, one);
            self.b.select(ok, mip, last)
        };
        let w = self.query(&t, "width", Some(lod));
        let h = if t.shape.one_d() {
            zero
        } else {
            self.query(&t, "height", Some(lod))
        };
        let (y, z) = match (t.shape.n(), t.shape.array()) {
            (1, true) => (self.query(&t, "array_size", None), zero),
            (1, false) => (h, zero),
            (_, true) => (h, self.query(&t, "array_size", None)),
            (3, false) if !t.shape.cube() => (h, self.query(&t, "depth", Some(lod))),
            _ => (h, zero),
        };
        let r = [w, y, z].map(|v| self.b.select(ok, v, zero));
        let r = [r[0], r[1], r[2], mips];
        let (lanes, float) = match i.controls & 3 {
            0 => (
                r.map(|v| {
                    let f = self.ff("air.convert.f.f32.u.i32", &[v]);
                    self.bits_of(f)
                }),
                true,
            ),
            1 => {
                let mut l = r.map(|v| self.ff("air.convert.f.f32.u.i32", &[v]));
                let fone = self.b.m.const_f32(1.0);
                for v in &mut l[..3] {
                    *v = self.b.fbin(BinOp::FDiv, fone, *v, self.fm);
                }
                (l.map(|v| self.bits_of(v)), true)
            }
            2 => (r, false),
            k => return Err(Fallback::Refused(format!("resinfo return type {k}"))),
        };
        self.put(i, res, lanes, float)
    }
}

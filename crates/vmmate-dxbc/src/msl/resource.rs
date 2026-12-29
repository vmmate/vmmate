//! Shader resources: typed SRVs (textures and typed buffers) with every sample /
//! gather / load / query instruction.
//!
//! Binding model (backend obligations):
//! - typed SRV t# -> `[[texture(#)]]`. D3D Texture1D(Array) has no Metal equivalent with
//!   mip maps (Metal 1D textures have none), so 1D SRVs are declared as 2D (array)
//!   textures and the backend creates D3D 1D textures as MTLTextureType2D(Array) with
//!   height 1. Textures any comparison instruction uses are declared as depth textures
//!   (`depth2d`, `depth2d_array`, `depthcube`, `depthcube_array`): bind a depth-format
//!   MTLTexture and a sampler with the D3D comparison function.
//! - D3D defines out-of-range loads (texel, mip, array slice, sample) to return 0; Metal
//!   leaves them undefined, so every `ld*` is bounds-checked against the texture's
//!   size. Array slices of samples are clamped like D3D (round to nearest, clamp).

use super::*;

/// D3D10_SB_RESOURCE_DIMENSION.
pub(super) mod dim {
    pub const BUFFER: u32 = 1;
    pub const TEX1D: u32 = 2;
    pub const TEX2D: u32 = 3;
    pub const TEX2DMS: u32 = 4;
    pub const TEX3D: u32 = 5;
    pub const CUBE: u32 = 6;
    pub const TEX1DARRAY: u32 = 7;
    pub const TEX2DARRAY: u32 = 8;
    pub const TEX2DMSARRAY: u32 = 9;
    pub const CUBEARRAY: u32 = 10;
}

/// A declared shader resource view.
#[derive(Clone, Debug)]
pub(super) struct Srv {
    /// D3D resource dimension (typed views).
    pub dim: u32,
    /// Sampled scalar type: "float", "uint" or "int".
    pub comp: &'static str,
    pub kind: memory::SrvKind,
}

/// The Metal texture type of a typed SRV (1D as 2D; see the module docs).
pub(super) fn metal_type(dim: u32, depth: bool) -> Result<&'static str> {
    use dim::*;
    Ok(match (dim, depth) {
        (BUFFER, false) => "texture_buffer",
        (TEX1D | TEX2D, false) => "texture2d",
        (TEX2DMS, false) => "texture2d_ms",
        (TEX3D, false) => "texture3d",
        (CUBE, false) => "texturecube",
        (TEX1DARRAY | TEX2DARRAY, false) => "texture2d_array",
        (TEX2DMSARRAY, false) => "texture2d_ms_array",
        (CUBEARRAY, false) => "texturecube_array",
        (TEX1D | TEX2D, true) => "depth2d",
        (TEX1DARRAY | TEX2DARRAY, true) => "depth2d_array",
        (CUBE, true) => "depthcube",
        (CUBEARRAY, true) => "depthcube_array",
        (d, true) => return unsupported(format!("comparison on resource dimension {d}")),
        (d, false) => return unsupported(format!("resource dimension {d}")),
    })
}

fn zero4(comp: &str) -> &'static str {
    match comp {
        "uint" => "uint4(0u)",
        "int" => "int4(0)",
        _ => "float4(0.0)",
    }
}

fn comp_ty(comp: &str) -> Ty {
    match comp {
        "uint" => Ty::U,
        "int" => Ty::I,
        _ => Ty::F,
    }
}

/// The swizzle a resource operand applies to the fetched value (`.xyzw` if none).
fn res_swizzle(op: &Operand) -> String {
    match op.select {
        Select::Swizzle(s) => format!(".{}", s.iter().map(|c| lane(*c)).collect::<String>()),
        Select::Select1(c) => format!(".{}", std::iter::repeat_n(lane(c), 4).collect::<String>()),
        _ => String::new(),
    }
}

/// Immediate texel offsets (aoffimmi extended token), sign-extended 4-bit values.
fn imm_offset(ins: &Instruction) -> [i32; 3] {
    ins.ext
        .iter()
        .find(|e| *e & 0x3f == 1)
        .map(|e| {
            let s = |shift: u32| (((e >> shift) & 0xf) as i32) << 28 >> 28;
            [s(9), s(13), s(17)]
        })
        .unwrap_or([0; 3])
}

/// How a dimension addresses texels.
struct Geo {
    /// Coordinate components D3D uses for the position (1D = 1, 2D = 2, 3D/cube = 3).
    n: usize,
    /// An array slice follows the position components.
    array: bool,
    cube: bool,
    /// D3D 1D emulated as 2D: Metal coordinates gain a y.
    one_d: bool,
}

fn geo(dim: u32) -> Geo {
    use dim::*;
    let (n, array, cube) = match dim {
        BUFFER | TEX1D => (1, false, false),
        TEX1DARRAY => (1, true, false),
        TEX2D | TEX2DMS => (2, false, false),
        TEX2DARRAY | TEX2DMSARRAY => (2, true, false),
        TEX3D => (3, false, false),
        CUBE => (3, false, true),
        _ => (3, true, true), // cube array
    };
    Geo {
        n,
        array,
        cube,
        one_d: matches!(dim, TEX1D | TEX1DARRAY),
    }
}

impl Gen<'_> {
    /// A typed SRV operand.
    fn srv(&self, op: &Operand) -> Result<(u32, Srv)> {
        if op.ty != reg::RESOURCE {
            return unsupported(format!("resource operand of register type {:#x}", op.ty));
        }
        let t = Self::reg_index(op, 0)?;
        let s = self
            .res
            .textures
            .get(&t)
            .cloned()
            .ok_or_else(|| TranslateError::Malformed(format!("texture t{t} not declared")))?;
        if s.kind != memory::SrvKind::Typed {
            return unsupported(format!("typed access to raw/structured t{t}"));
        }
        Ok((t, s))
    }

    fn sampler(op: &Operand) -> u64 {
        op.indices.first().map_or(0, |i| i.imm)
    }

    /// Records that texture `t` is read through sampler `s` (declared samplers only, so the
    /// app-chosen register stays below 16).
    fn pair(&mut self, t: u32, s: u64) {
        if let Ok(s) = u32::try_from(s)
            && self.res.samplers.contains_key(&s)
        {
            self.res.sample_pairs.insert((t, s));
        }
    }

    /// `{` + local declarations; pair with `close`.
    pub(super) fn open(&mut self, decls: &[String]) {
        self.line("{");
        self.indent += 1;
        for d in decls {
            self.line(d);
        }
    }

    pub(super) fn close(&mut self) {
        self.indent -= 1;
        self.line("}");
    }

    /// Sample-style coordinates from `vmm_c` (a float4 local): position, then
    /// `, slice` for arrays, plus the immediate offset argument if any.
    fn sample_coords(&self, t: u32, g: &Geo, ins: &Instruction) -> Result<(String, String)> {
        let pos = match (g.n, g.one_d) {
            (1, _) => "float2(vmm_c.x, 0.5)".to_string(),
            (2, _) => "vmm_c.xy".to_string(),
            _ => "vmm_c.xyz".to_string(),
        };
        let slice = ["x", "y", "z", "w"][g.n];
        let pos = if g.array {
            format!(
                "{pos}, uint(clamp(rint(vmm_c.{slice}), 0.0, float(t{t}.get_array_size() - 1u)))"
            )
        } else {
            pos
        };
        let o = imm_offset(ins);
        let off = if o == [0; 3] {
            String::new()
        } else if g.cube {
            return unsupported("texel offsets on cube textures");
        } else if g.n == 3 {
            format!(", int3({}, {}, {})", o[0], o[1], o[2])
        } else {
            format!(", int2({}, {})", o[0], o[1])
        };
        Ok((pos, off))
    }

    /// sample, sample_b, sample_l, sample_d, sample_c, sample_c_lz.
    pub(super) fn sample(&mut self, ins: &Instruction) -> Result<()> {
        let name = ins.op.name;
        let (t, srv) = self.srv(&ins.operands[2])?;
        if matches!(srv.dim, dim::BUFFER | dim::TEX2DMS | dim::TEX2DMSARRAY) {
            return unsupported(format!("{name} on resource dimension {}", srv.dim));
        }
        let g = geo(srv.dim);
        let s = Self::sampler(&ins.operands[3]);
        self.pair(t, s);
        let coord = self.src(&ins.operands[1], Ty::F)?;
        let (pos, off) = self.sample_coords(t, &g, ins)?;
        let scalar = |i: usize, me: &Self| -> Result<String> {
            Ok(format!("({}).x", me.src(&ins.operands[i], Ty::F)?))
        };
        let opt = match name {
            "sample_b" => format!(", bias({})", scalar(4, self)?),
            "sample_l" => format!(", level({})", scalar(4, self)?),
            "sample_c_lz" => ", level(0)".into(),
            "sample_d" => {
                let gx = self.src(&ins.operands[4], Ty::F)?;
                let gy = self.src(&ins.operands[5], Ty::F)?;
                match (g.n, g.cube) {
                    (1, _) => format!(", gradient2d(float2(({gx}).x, 0.0), float2(({gy}).x, 0.0))"),
                    (2, _) => format!(", gradient2d(({gx}).xy, ({gy}).xy)"),
                    (_, false) => format!(", gradient3d(({gx}).xyz, ({gy}).xyz)"),
                    (_, true) => format!(", gradientcube(({gx}).xyz, ({gy}).xyz)"),
                }
            }
            _ => String::new(),
        };
        let depth = self.res.depth.contains(&t);
        let expr = if name.starts_with("sample_c") {
            let r = scalar(4, self)?;
            format!("float4(t{t}.sample_compare(s{s}, {pos}, {r}{opt}{off}))")
        } else if depth {
            // a depth texture samples one channel: D3D sees (d, 0, 0, 1)
            format!("float4(t{t}.sample(s{s}, {pos}{opt}{off}), 0.0, 0.0, 1.0)")
        } else {
            format!("t{t}.sample(s{s}, {pos}{opt}{off})")
        };
        let swz = res_swizzle(&ins.operands[2]);
        let ty = if depth { Ty::F } else { comp_ty(srv.comp) };
        self.open(&[format!("float4 vmm_c = {coord};")]);
        self.store(
            &ins.operands[0],
            &format!("({expr}){swz}"),
            ty,
            ins.saturate,
        )?;
        self.close();
        Ok(())
    }

    /// gather4, gather4_c, gather4_po, gather4_po_c.
    pub(super) fn gather(&mut self, ins: &Instruction) -> Result<()> {
        let name = ins.op.name;
        let po = name.starts_with("gather4_po");
        let (ri, si) = if po { (3, 4) } else { (2, 3) };
        let (t, srv) = self.srv(&ins.operands[ri])?;
        if !matches!(
            srv.dim,
            dim::TEX2D | dim::TEX2DARRAY | dim::CUBE | dim::CUBEARRAY
        ) {
            return unsupported(format!("{name} on resource dimension {}", srv.dim));
        }
        let g = geo(srv.dim);
        let s = Self::sampler(&ins.operands[si]);
        self.pair(t, s);
        // the sampler operand's swizzle picks the gathered channel
        let channel = match ins.operands[si].select {
            Select::Swizzle(sw) => sw[0],
            Select::Select1(c) => c,
            _ => 0,
        };
        let coord = self.src(&ins.operands[1], Ty::F)?;
        let (pos, imm_off) = self.sample_coords(t, &g, ins)?;
        let mut decls = vec![format!("float4 vmm_c = {coord};")];
        let off = if po {
            if g.cube {
                return unsupported(format!("{name} on a cube texture"));
            }
            // Programmable offsets: the low 6 bits, sign-extended ([-32, 31]); Metal's
            // offset argument is limited to [-8, 7], so shift the coordinates by whole
            // texels of mip 0 (gather always reads mip 0) instead.
            let o = self.src(&ins.operands[2], Ty::I)?;
            decls.push(format!("int2 vmm_o = ({o}).xy << 26 >> 26;"));
            decls.push(format!(
                "vmm_c.xy += float2(vmm_o) / float2(t{t}.get_width(0), t{t}.get_height(0));"
            ));
            String::new()
        } else {
            imm_off
        };
        let off_or_zero = if off.is_empty() && !g.cube {
            ", int2(0)".to_string()
        } else {
            off
        };
        let depth = self.res.depth.contains(&t);
        let expr = if name.ends_with("_c") {
            let r = self.src(&ins.operands[si + 1], Ty::F)?;
            format!("t{t}.gather_compare(s{s}, {pos}, ({r}).x{off_or_zero})")
        } else if depth {
            // a one-channel depth texture: y/z gather 0, w gathers 1 (D3D R-only formats)
            match channel {
                0 => format!("t{t}.gather(s{s}, {pos}{off_or_zero})"),
                3 => "float4(1.0)".into(),
                _ => "float4(0.0)".into(),
            }
        } else {
            let c = ["x", "y", "z", "w"][channel as usize & 3];
            format!("t{t}.gather(s{s}, {pos}{off_or_zero}, component::{c})")
        };
        let swz = res_swizzle(&ins.operands[ri]);
        let ty = if depth { Ty::F } else { comp_ty(srv.comp) };
        self.open(&decls);
        self.store(
            &ins.operands[0],
            &format!("({expr}){swz}"),
            ty,
            ins.saturate,
        )?;
        self.close();
        Ok(())
    }

    /// Texture t's size query `query` (`get_width`, ...), at mip level `lod` when given. With
    /// `MslOpt::SPECLOAD` the level-0 value is read once at the body's top under a name
    /// ([`Gen::take_body`]) and a level's size is derived from it as Metal defines it,
    /// max(size >> level, 1); otherwise the query runs where it is used.
    fn tex_size(&mut self, t: u32, query: &str, lod: Option<&str>) -> String {
        if !self.opts.msl.has(MslOpt::SPECLOAD) {
            return format!("t{t}.{query}({})", lod.unwrap_or_default());
        }
        let name = format!("vmm_t{t}_{}", query.trim_start_matches("get_"));
        self.dims
            .entry(name.clone())
            .or_insert_with(|| format!("uint {name} = t{t}.{query}();"));
        match lod {
            Some(l) => format!("max({name} >> {l}, 1u)"),
            None => name,
        }
    }

    /// D3D's out-of-range ld value for a guarded read (not `MslOpt::HWLD`): 0 in the format's
    /// components and the format's default (alpha 1) in missing ones. The shader does not know
    /// the bound format, so a float texture's alpha default comes from a sample outside it with
    /// a clamp_to_zero sampler (Metal: (0,0,0,0) with alpha, (0,0,0,1) without), read once at
    /// the body's top; multisample, buffer and integer views keep an all-zero value.
    fn ld_oob(&mut self, t: u32, srv: &Srv, g: &Geo, ms: bool) -> String {
        if srv.comp != "float" || ms || srv.dim == dim::BUFFER {
            return zero4(srv.comp).to_string();
        }
        let coord = if g.n == 3 {
            "float3(-1.0)"
        } else {
            "float2(-1.0)"
        };
        let slice = if g.array { ", 0u" } else { "" };
        let name = format!("vmm_t{t}_adef");
        self.dims.entry(name.clone()).or_insert_with(|| {
            format!("float {name} = t{t}.sample(vmm_clamp0, {coord}{slice}, level(0.0)).w;")
        });
        self.dims.entry("vmm_clamp0".into()).or_insert_with(|| {
            "constexpr sampler vmm_clamp0(address::clamp_to_zero, filter::nearest);".into()
        });
        format!("float4(0.0, 0.0, 0.0, {name})")
    }

    /// ld and ld_ms, bounds-checked (out of range reads return 0 in the format's components and
    /// the default in missing ones, as in D3D).
    pub(super) fn load(&mut self, ins: &Instruction) -> Result<()> {
        let ms = ins.op.name == "ld_ms";
        let (t, srv) = self.srv(&ins.operands[2])?;
        if self.res.depth.contains(&t) {
            return unsupported("ld on a texture also used for comparison sampling");
        }
        let is_ms = matches!(srv.dim, dim::TEX2DMS | dim::TEX2DMSARRAY);
        if ms != is_ms || srv.dim == dim::CUBE || srv.dim == dim::CUBEARRAY {
            return unsupported(format!("{} on resource dimension {}", ins.op.name, srv.dim));
        }
        let g = geo(srv.dim);
        let coord = self.src(&ins.operands[1], Ty::I)?;
        let o = imm_offset(ins);
        let mut decls = vec![format!(
            "uint4 vmm_i = as_type<uint4>(as_type<int4>({coord}) + int4({}, {}, {}, 0));",
            o[0], o[1], o[2]
        )];
        // MslOpt::HWLD (only effective where the executor's self-test proved it): the hardware
        // already returns D3D's out-of-range value, so the read takes the raw coordinates
        let hw = self.opts.msl.has(MslOpt::HWLD);
        // MslOpt::SPECLOAD: the read runs unconditionally at coordinates clamped into the texture
        // and its result is selected against D3D's zero, so no branch wraps the fetch
        let sel = !hw && self.opts.msl.has(MslOpt::SPECLOAD);
        let clamp = |v: String, size: &str| {
            if sel {
                format!("min({v}, {size} - 1u)")
            } else {
                v
            }
        };
        let (cond, read) = if srv.dim == dim::BUFFER {
            if hw {
                (String::new(), format!("t{t}.read(vmm_i.x)"))
            } else {
                let width = self.tex_size(t, "get_width", None);
                let at = if sel {
                    format!("min(vmm_i.x, max({width}, 1u) - 1u)")
                } else {
                    "vmm_i.x".to_string()
                };
                (format!("vmm_i.x < {width}"), format!("t{t}.read({at})"))
            }
        } else {
            let lane = |i: usize| ["x", "y", "z", "w"][i];
            let mut conds = Vec::new();
            let lod = if ms {
                String::new()
            } else if hw {
                "vmm_i.w".to_string()
            } else {
                let levels = self.tex_size(t, "get_num_mip_levels", None);
                conds.push(format!("vmm_i.w < {levels}"));
                decls.push(format!("uint vmm_l = min(vmm_i.w, {levels} - 1u);"));
                "vmm_l".to_string()
            };
            let l = (!ms).then_some("vmm_l");
            let mut lanes = Vec::new();
            for (i, query) in ["get_width", "get_height", "get_depth"]
                .into_iter()
                .enumerate()
                .take(g.n)
            {
                if !hw {
                    let size = self.tex_size(t, query, l);
                    conds.push(format!("vmm_i.{} < {size}", lane(i)));
                    lanes.push(clamp(format!("vmm_i.{}", lane(i)), &size));
                }
            }
            let pos = match (g.n, sel) {
                (1, _) if hw => "uint2(vmm_i.x, 0u)".to_string(),
                (1, _) => format!("uint2({}, 0u)", lanes[0]),
                (2, false) => "vmm_i.xy".to_string(),
                (_, false) => "vmm_i.xyz".to_string(),
                (2, true) => format!("uint2({})", lanes.join(", ")),
                (_, true) => format!("uint3({})", lanes.join(", ")),
            };
            let mut args = vec![pos];
            if g.array {
                let sl = lane(g.n);
                if hw {
                    args.push(format!("vmm_i.{sl}"));
                } else {
                    let slices = self.tex_size(t, "get_array_size", None);
                    conds.push(format!("vmm_i.{sl} < {slices}"));
                    args.push(clamp(format!("vmm_i.{sl}"), &slices));
                }
            }
            if ms {
                let sidx = self.src(&ins.operands[3], Ty::U)?;
                decls.push(format!("uint vmm_s = ({sidx}).x;"));
                if hw {
                    args.push("vmm_s".into());
                } else {
                    let samples = self.tex_size(t, "get_num_samples", None);
                    conds.push(format!("vmm_s < {samples}"));
                    args.push(clamp("vmm_s".into(), &samples));
                }
            } else {
                args.push(lod);
            }
            (
                conds.join(" && "),
                format!("t{t}.read({})", args.join(", ")),
            )
        };
        let swz = res_swizzle(&ins.operands[2]);
        let oob = if hw {
            String::new()
        } else {
            self.ld_oob(t, &srv, &g, ms)
        };
        self.open(&decls);
        let expr = if hw {
            format!("{read}{swz}")
        } else if sel {
            format!("select({oob}, {read}, {cond}){swz}")
        } else {
            format!("(({cond}) ? {read} : {oob}){swz}")
        };
        self.store(&ins.operands[0], &expr, comp_ty(srv.comp), ins.saturate)?;
        self.close();
        Ok(())
    }

    /// resinfo: (width, height, depth or array size, mip count) of a mip level.
    pub(super) fn resinfo(&mut self, ins: &Instruction) -> Result<()> {
        // A typed UAV (RWTexture*.GetDimensions): its one mip level.
        let (name, d, uav) = if ins.operands[2].ty == reg::UNORDERED_ACCESS_VIEW {
            let (n, d, _) = self.typed_uav(&ins.operands[2])?;
            (format!("u{n}"), d, true)
        } else {
            let (t, srv) = self.srv(&ins.operands[2])?;
            (format!("t{t}"), srv.dim, false)
        };
        if d == dim::BUFFER {
            return unsupported("resinfo on a buffer (bufinfo is the buffer query)");
        }
        let t = &name;
        let g = geo(d);
        let ms = matches!(d, dim::TEX2DMS | dim::TEX2DMSARRAY);
        let mip = self.src(&ins.operands[1], Ty::U)?;
        let l = if ms || uav { "" } else { "vmm_s" };
        let w = format!("{t}.get_width({l})");
        let h = if g.one_d {
            "0u".into()
        } else {
            format!("{t}.get_height({l})")
        };
        let (y, z) = match (g.n, g.array) {
            (1, true) => (format!("{t}.get_array_size()"), "0u".to_string()),
            (1, false) => (h, "0u".into()),
            (_, true) => (h, format!("{t}.get_array_size()")),
            (3, false) if !g.cube => (h, format!("{t}.get_depth({l})")),
            _ => (h, "0u".into()),
        };
        let mips = if ms || uav {
            "1u".to_string()
        } else {
            format!("{t}.get_num_mip_levels()")
        };
        let decls = vec![
            format!("uint vmm_l = ({mip}).x;"),
            format!("uint vmm_m = {mips};"),
            "uint vmm_s = min(vmm_l, vmm_m - 1u);".to_string(),
            format!(
                "uint4 vmm_r = vmm_l < vmm_m ? uint4({w}, {y}, {z}, vmm_m) : uint4(0u, 0u, 0u, vmm_m);"
            ),
        ];
        let swz = res_swizzle(&ins.operands[2]);
        // return type (instruction flags): 0 float, 1 reciprocal float, 2 uint
        let (v, ty) = match ins.controls & 3 {
            0 => ("float4(vmm_r)".to_string(), Ty::F),
            1 => (
                "float4(1.0 / float3(vmm_r.xyz), float(vmm_r.w))".to_string(),
                Ty::F,
            ),
            2 => ("vmm_r".to_string(), Ty::U),
            r => return unsupported(format!("resinfo return type {r}")),
        };
        self.open(&decls);
        self.store(&ins.operands[0], &format!("({v}){swz}"), ty, ins.saturate)?;
        self.close();
        Ok(())
    }

    /// sample_info on a multisampled texture: (sample count, 0, 0, 0).
    pub(super) fn sample_info(&mut self, ins: &Instruction) -> Result<()> {
        if ins.operands[1].ty == reg::RASTERIZER {
            return unsupported(
                "sample_info on the rasterizer (Metal has no sample count builtin)",
            );
        }
        let (t, srv) = self.srv(&ins.operands[1])?;
        if !matches!(srv.dim, dim::TEX2DMS | dim::TEX2DMSARRAY) {
            return unsupported("sample_info on a non-multisampled resource");
        }
        let swz = res_swizzle(&ins.operands[1]);
        let n = format!("uint4(t{t}.get_num_samples(), 0u, 0u, 0u)");
        if ins.controls & 1 != 0 {
            self.store(&ins.operands[0], &format!("({n}){swz}"), Ty::U, false)
        } else {
            self.store(
                &ins.operands[0],
                &format!("float4({n}){swz}"),
                Ty::F,
                ins.saturate,
            )
        }
    }

    /// lod: (clamped, unclamped, 0, 0) level of detail.
    pub(super) fn lod(&mut self, ins: &Instruction) -> Result<()> {
        if self.kind != ShaderKind::Pixel {
            return unsupported("lod outside pixel shaders");
        }
        let (t, srv) = self.srv(&ins.operands[2])?;
        let g = geo(srv.dim);
        if matches!(srv.dim, dim::BUFFER | dim::TEX2DMS | dim::TEX2DMSARRAY) {
            return unsupported(format!("lod on resource dimension {}", srv.dim));
        }
        let s = Self::sampler(&ins.operands[3]);
        self.pair(t, s);
        let coord = self.src(&ins.operands[1], Ty::F)?;
        let pos = match g.n {
            1 => "float2(vmm_c.x, 0.5)",
            2 => "vmm_c.xy",
            _ => "vmm_c.xyz",
        };
        let swz = res_swizzle(&ins.operands[2]);
        self.open(&[format!("float4 vmm_c = {coord};")]);
        let v = format!(
            "float4(t{t}.calculate_clamped_lod(s{s}, {pos}), t{t}.calculate_unclamped_lod(s{s}, {pos}), 0.0, 0.0){swz}"
        );
        self.store(&ins.operands[0], &v, Ty::F, ins.saturate)?;
        self.close();
        Ok(())
    }

    /// bufinfo on a typed buffer: element count in every component.
    pub(super) fn bufinfo(&mut self, ins: &Instruction) -> Result<()> {
        let op = &ins.operands[1];
        let raw = op.ty == reg::UNORDERED_ACCESS_VIEW
            || self
                .res
                .textures
                .get(&Self::reg_index(op, 0)?)
                .is_some_and(|s| s.kind != memory::SrvKind::Typed);
        if raw {
            return self.mem_bufinfo(ins);
        }
        let (t, srv) = self.srv(op)?;
        if srv.dim != dim::BUFFER {
            return unsupported("bufinfo on a texture");
        }
        let swz = res_swizzle(&ins.operands[1]);
        self.store(
            &ins.operands[0],
            &format!("uint4(t{t}.get_width()){swz}"),
            Ty::U,
            false,
        )
    }
}

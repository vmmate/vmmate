//! Word-addressed memory and UAVs: raw / structured buffer SRVs, typed / raw /
//! structured UAVs, thread group shared memory (TGSM), atomics and `sync`.
//!
//! Binding model (backend obligations):
//! - raw and structured SRVs t# are `texture_buffer<uint>` at `[[texture(#)]]`: bind an
//!   R32Uint texture-buffer view over the D3D buffer range (width = bytes / 4).
//! - typed UAVs u# are textures (access::read, ::write or ::read_write, as the shader
//!   uses the slot; see `UavAccess`) at `[[texture(UAV_TEXTURE_SLOT_BASE + #)]]`
//!   (1D as height-1 2D, like SRVs).
//! - raw and structured UAVs u# are `device uint *` at `[[buffer(UAV_BUFFER_SLOT_BASE +
//!   #)]]` (pixel and compute stages only, where vertex-buffer slots are free), with
//!   their byte sizes in `constant uint *` at `[[buffer(UAV_SIZES_SLOT)]]` (entry #
//!   = size of u#, a multiple of 4; 0 for an unbound slot).
//! - the hidden counter of raw / structured UAV u# (imm_atomic_alloc / imm_atomic_consume:
//!   AppendStructuredBuffer, ConsumeStructuredBuffer, IncrementCounter, DecrementCounter) is
//!   a `device atomic_uint *` at `[[buffer(UAV_COUNTER_SLOT_BASE + #)]]` (u0-u7; a raw UAV at
//!   that slot is refused): 4 bytes holding the count, which the executor sets to the
//!   initial count at bind time and CopyStructureCount reads. alloc returns the count
//!   before its increment, consume the count after its decrement (D3D11.3 functional
//!   spec 5.3.10).
//! - TGSM is `threadgroup uint` arrays declared in the kernel.
//!
//! Every access is bounds-checked as D3D defines it: out-of-range loads return 0,
//! stores and atomics are dropped (atomics return 0).

use super::resource::dim;
use super::*;

/// UAV u# typed textures bind at texture(UAV_TEXTURE_SLOT_BASE + #) (112-127); an SRV t# of
/// the same shader must not take that slot (see `MAX_TEXTURES`).
pub const UAV_TEXTURE_SLOT_BASE: u32 = super::bindidx::UAV_TEXTURE_BASE;
/// UAV u# raw/structured buffers bind at buffer(UAV_BUFFER_SLOT_BASE + #).
pub const UAV_BUFFER_SLOT_BASE: u32 = super::bindidx::UAV_BUFFER_BASE;
/// The hidden append/consume counter of raw/structured UAV u# (u0-u7) binds at
/// buffer(UAV_COUNTER_SLOT_BASE + #), as vmmate-dxil's slot model places it (the executor
/// binds both alike).
pub const UAV_COUNTER_SLOT_BASE: u32 = super::bindidx::UAV_COUNTER_BASE;
/// Byte sizes of the raw/structured UAVs (uint per UAV slot).
pub const UAV_SIZES_SLOT: u32 = super::bindidx::UAV_SIZES;
/// D3D11_SB_GLOBALLY_COHERENT_ACCESS (opcode token bit 16, HLSL `globallycoherent`) of a UAV
/// declaration, in `Instruction::controls` (token bits 11-23).
pub(super) const UAV_GLOBALLY_COHERENT: u32 = 1 << 5;
/// UAV slots (D3D11.0 has 8; 16 for D3D12 compute and D3D11.1: buffers at 0-15, where the
/// pixel and compute stages have no vertex buffers, constant buffers from 16).
pub const MAX_UAVS: u32 = super::bindidx::UAVS;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SrvKind {
    Typed,
    Raw,
    /// Structure stride in bytes (a multiple of 4).
    Structured(u32),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum UavKind {
    Typed { dim: u32, comp: &'static str },
    Raw,
    Structured(u32),
}

/// A TGSM declaration: size in 32-bit words; stride in bytes (0 = raw).
#[derive(Clone, Copy, Debug)]
pub(super) struct Tgsm {
    pub words: u32,
    pub stride: u32,
}

/// The Metal texture type of a typed UAV.
pub(super) fn uav_texture_type(d: u32) -> Result<&'static str> {
    Ok(match d {
        dim::BUFFER => "texture_buffer",
        dim::TEX1D | dim::TEX2D => "texture2d",
        dim::TEX1DARRAY | dim::TEX2DARRAY => "texture2d_array",
        dim::TEX3D => "texture3d",
        d => return unsupported(format!("typed UAV dimension {d}")),
    })
}

/// The in-bounds condition of word `vmm_a + k`.
type WordCheck = Box<dyn Fn(u32) -> String>;

/// A word-addressed memory operand.
struct Mem {
    /// Number of 32-bit words (an MSL expression).
    len: String,
    /// Read word `i` (unchecked).
    read: fn(&str, &str) -> String,
    /// Name in MSL.
    name: String,
    /// Bytes per structure (0 = raw).
    stride: u32,
    /// Writable / atomic pointer space ("device", "threadgroup"; None for SRVs).
    space: Option<&'static str>,
    /// Pointer space of `name` when it is a word array (`MslOpt::WIDE` casts it to packed
    /// vectors); None for texture buffers.
    ptr: Option<&'static str>,
}

fn read_tb(name: &str, i: &str) -> String {
    format!("{name}.read({i}).x")
}

fn read_arr(name: &str, i: &str) -> String {
    format!("{name}[{i}]")
}

fn zero(comp: &str) -> &'static str {
    match comp {
        "uint" => "uint4(0u)",
        "int" => "int4(0)",
        _ => "float4(0.0)",
    }
}

fn ty_of(comp: &str) -> Ty {
    match comp {
        "uint" => Ty::U,
        "int" => Ty::I,
        _ => Ty::F,
    }
}

impl Gen<'_> {
    fn mem(&self, op: &Operand) -> Result<Mem> {
        let n = Self::reg_index(op, 0)?;
        let missing = |what: &str| TranslateError::Malformed(format!("{what}{n} not declared"));
        Ok(match op.ty {
            reg::RESOURCE => {
                let srv = self.res.textures.get(&n).ok_or_else(|| missing("t"))?;
                let stride = match srv.kind {
                    SrvKind::Raw => 0,
                    SrvKind::Structured(s) => s,
                    SrvKind::Typed => {
                        return unsupported(format!("raw/structured access to typed t{n}"));
                    }
                };
                match self.res.srv_buffers.get(&n) {
                    Some(slot) => Mem {
                        len: format!("(vmm_uav_bytes[{slot}] / 4u)"),
                        read: read_arr,
                        name: format!("t{n}"),
                        stride,
                        space: None,
                        ptr: Some("device const"),
                    },
                    None => Mem {
                        len: format!("t{n}.get_width()"),
                        read: read_tb,
                        name: format!("t{n}"),
                        stride,
                        space: None,
                        ptr: None,
                    },
                }
            }
            reg::UNORDERED_ACCESS_VIEW => {
                let uav = self.res.uavs.get(&n).ok_or_else(|| missing("u"))?;
                let stride = match uav {
                    UavKind::Raw => 0,
                    UavKind::Structured(s) => *s,
                    UavKind::Typed { .. } => {
                        return unsupported(format!("raw/structured access to typed u{n}"));
                    }
                };
                // a globallycoherent UAV's packed (MslOpt::WIDE) accesses keep its coherence
                let ptr = if self.res.coherent.contains(&n) {
                    "coherent(device) device"
                } else {
                    "device"
                };
                Mem {
                    len: format!("(vmm_uav_bytes[{n}] / 4u)"),
                    read: read_arr,
                    name: format!("u{n}"),
                    stride,
                    space: Some("device"),
                    ptr: Some(ptr),
                }
            }
            reg::THREAD_GROUP_SHARED_MEMORY => {
                let g = self.res.tgsm.get(&n).ok_or_else(|| missing("g"))?;
                Mem {
                    len: format!("{}u", g.words),
                    read: read_arr,
                    name: format!("g{n}"),
                    stride: g.stride,
                    space: Some("threadgroup"),
                    ptr: Some("threadgroup"),
                }
            }
            t => return unsupported(format!("memory operand of register type {t:#x}")),
        })
    }

    /// Address declarations for raw (`addr` = byte address) or structured (`addr` =
    /// index, `off` = byte offset) access; returns the declarations and a function
    /// giving the in-bounds condition of word `k` (word index `vmm_a + k`).
    fn address(
        &self,
        m: &Mem,
        addr: &Operand,
        off: Option<&Operand>,
    ) -> Result<(Vec<String>, WordCheck)> {
        let a = self.src(addr, Ty::U)?;
        let mut decls = vec![format!("uint vmm_n = {};", m.len)];
        let sw = m.stride / 4;
        if m.stride == 0 {
            decls.push(format!("uint vmm_a = ({a}).x >> 2;"));
            return Ok((decls, Box::new(|k| format!("vmm_a + {k}u < vmm_n"))));
        }
        let off = off
            .ok_or_else(|| TranslateError::Malformed("structured access without offset".into()))?;
        let o = self.src(off, Ty::U)?;
        decls.push(format!("uint vmm_si = ({a}).x;"));
        decls.push(format!("uint vmm_so = ({o}).x >> 2;"));
        decls.push(format!("uint vmm_a = vmm_si * {sw}u + vmm_so;"));
        // index within the buffer's whole structures, offset within one structure
        Ok((
            decls,
            Box::new(move |k| format!("vmm_si < vmm_n / {sw}u && vmm_so + {k}u < {sw}u")),
        ))
    }

    /// ld_raw / ld_structured.
    pub(super) fn mem_load(&mut self, ins: &Instruction) -> Result<()> {
        let structured = ins.op.name == "ld_structured";
        let ri = if structured { 3 } else { 2 };
        let m = self.mem(&ins.operands[ri])?;
        if structured != (m.stride != 0) {
            return unsupported(format!("{} on a mismatched resource", ins.op.name));
        }
        let off = structured.then(|| &ins.operands[2]);
        let (decls, ok) = self.address(&m, &ins.operands[1], off)?;
        // MslOpt::SPECLOAD: each word is read at its index clamped into the resource and
        // selected against D3D's zero (no branch around the load); a zero-word view reads
        // word 0 of its binding (the executor's dummy buffer for unbound slots)
        let spec = self.opts.msl.has(MslOpt::SPECLOAD);
        let words: Vec<String> = (0..4u32)
            .map(|k| {
                let i = format!("vmm_a + {k}u");
                if spec {
                    let at = format!("min({i}, max(vmm_n, 1u) - 1u)");
                    format!("select(0u, {}, {})", (m.read)(&m.name, &at), ok(k))
                } else {
                    format!("({} ? {} : 0u)", ok(k), (m.read)(&m.name, &i))
                }
            })
            .collect();
        let mut value = format!("uint4({})", words.join(", "));
        let swz = match ins.operands[ri].select {
            Select::Swizzle(s) => format!(".{}", s.iter().map(|c| lane(*c)).collect::<String>()),
            _ => String::new(),
        };
        // MslOpt::WIDE: the words the destination takes, read as one packed vector when all
        // are in bounds (the checks are monotonic in k), else word by word as above. Not with
        // SPECLOAD: a clamped packed read could pass the end of a view shorter than the vector
        let need = match (ins.operands[ri].select, ins.operands[0].select) {
            (Select::Swizzle(s), Select::Mask(mask)) => (0..4)
                .filter(|i| mask & (1 << i) != 0)
                .map(|i| u32::from(s[i]) + 1)
                .max()
                .unwrap_or(0),
            _ => 4,
        };
        if let Some(p) = m
            .ptr
            .filter(|_| self.opts.msl.has(MslOpt::WIDE) && !spec && need >= 2)
        {
            let wide = format!("*({p} packed_uint{need} *)(&{}[vmm_a])", m.name);
            let wide = match need {
                2 => format!("uint4(uint2({wide}), 0u, 0u)"),
                3 => format!("uint4(uint3({wide}), 0u)"),
                _ => format!("uint4({wide})"),
            };
            value = format!("({} ? {wide} : {value})", ok(need - 1));
        }
        self.open(&decls);
        self.store(&ins.operands[0], &format!("{value}{swz}"), Ty::U, false)?;
        self.close();
        Ok(())
    }

    /// store_raw / store_structured: the mask's components go to consecutive words.
    pub(super) fn mem_store(&mut self, ins: &Instruction) -> Result<()> {
        let structured = ins.op.name == "store_structured";
        let m = self.mem(&ins.operands[0])?;
        if m.space.is_none() {
            return Err(TranslateError::Malformed(
                "store to a read-only resource".into(),
            ));
        }
        if structured != (m.stride != 0) {
            return unsupported(format!("{} on a mismatched resource", ins.op.name));
        }
        let mask = match ins.operands[0].select {
            Select::Mask(m) => m,
            _ => 0xf,
        };
        let count = match mask {
            0x1 => 1,
            0x3 => 2,
            0x7 => 3,
            0xf => 4,
            m => {
                return Err(TranslateError::Malformed(format!(
                    "{} mask {m:#x} (must be .x/.xy/.xyz/.xyzw)",
                    ins.op.name
                )));
            }
        };
        let off = structured.then(|| &ins.operands[2]);
        let vi = if structured { 3 } else { 2 };
        let (mut decls, ok) = self.address(&m, &ins.operands[1], off)?;
        decls.push(format!(
            "uint4 vmm_v = {};",
            self.src(&ins.operands[vi], Ty::U)?
        ));
        self.open(&decls);
        // MslOpt::WIDE: all words in bounds -> one packed store, else word by word
        let wide = m
            .ptr
            .filter(|_| self.opts.msl.has(MslOpt::WIDE) && count >= 2);
        if let Some(p) = wide {
            let lanes: String = (0..count).map(|k| lane(k as u8)).collect();
            self.line(&format!(
                "if ({}) *({p} packed_uint{count} *)(&{}[vmm_a]) = vmm_v.{lanes};",
                ok(count as u32 - 1),
                m.name
            ));
            self.line("else {");
            self.indent += 1;
        }
        for k in 0..count {
            let l = lane(k as u8);
            self.line(&format!(
                "if ({}) {}[vmm_a + {k}u] = vmm_v.{l};",
                ok(k),
                m.name
            ));
        }
        if wide.is_some() {
            self.indent -= 1;
            self.line("}");
        }
        self.close();
        Ok(())
    }

    /// [`Self::uav_coord`] with each coordinate clamped into the view (`MslOpt::SPECLOAD`
    /// reads): the same in-bounds condition, arguments that never leave the texture.
    fn uav_coord_clamped(n: u32, d: u32) -> (String, String) {
        let u = format!("u{n}");
        let c = |lane: &str, size: &str| format!("min(vmm_c.{lane}, max({u}.{size}(), 1u) - 1u)");
        let (_, cond) = Self::uav_coord(n, d);
        let args = match d {
            dim::BUFFER => c("x", "get_width"),
            dim::TEX1D => format!("uint2({}, 0u)", c("x", "get_width")),
            dim::TEX1DARRAY => format!(
                "uint2({}, 0u), {}",
                c("x", "get_width"),
                c("y", "get_array_size")
            ),
            dim::TEX2D => format!("uint2({}, {})", c("x", "get_width"), c("y", "get_height")),
            dim::TEX2DARRAY => format!(
                "uint2({}, {}), {}",
                c("x", "get_width"),
                c("y", "get_height"),
                c("z", "get_array_size")
            ),
            _ => format!(
                "uint3({}, {}, {})",
                c("x", "get_width"),
                c("y", "get_height"),
                c("z", "get_depth")
            ),
        };
        (args, cond)
    }

    /// Typed UAV coordinate arguments and bounds for u{n} of dimension `d` from the
    /// uint4 local `vmm_c`.
    fn uav_coord(n: u32, d: u32) -> (String, String) {
        let u = format!("u{n}");
        match d {
            dim::BUFFER => ("vmm_c.x".into(), format!("vmm_c.x < {u}.get_width()")),
            dim::TEX1D => (
                "uint2(vmm_c.x, 0u)".into(),
                format!("vmm_c.x < {u}.get_width()"),
            ),
            dim::TEX1DARRAY => (
                "uint2(vmm_c.x, 0u), vmm_c.y".into(),
                format!("vmm_c.x < {u}.get_width() && vmm_c.y < {u}.get_array_size()"),
            ),
            dim::TEX2D => (
                "vmm_c.xy".into(),
                format!("vmm_c.x < {u}.get_width() && vmm_c.y < {u}.get_height()"),
            ),
            dim::TEX2DARRAY => (
                "vmm_c.xy, vmm_c.z".into(),
                format!(
                    "vmm_c.x < {u}.get_width() && vmm_c.y < {u}.get_height() && vmm_c.z < {u}.get_array_size()"
                ),
            ),
            _ => (
                "vmm_c.xyz".into(),
                format!(
                    "vmm_c.x < {u}.get_width() && vmm_c.y < {u}.get_height() && vmm_c.z < {u}.get_depth()"
                ),
            ),
        }
    }

    pub(super) fn typed_uav(&self, op: &Operand) -> Result<(u32, u32, &'static str)> {
        let n = Self::reg_index(op, 0)?;
        match self.res.uavs.get(&n) {
            Some(UavKind::Typed { dim, comp }) => Ok((n, *dim, comp)),
            Some(_) => unsupported(format!("typed access to raw/structured u{n}")),
            None => Err(TranslateError::Malformed(format!("u{n} not declared"))),
        }
    }

    /// ld_uav_typed / store_uav_typed.
    pub(super) fn uav_typed(&mut self, ins: &Instruction) -> Result<()> {
        let store = ins.op.name == "store_uav_typed";
        let ui = if store { 0 } else { 2 };
        let (n, d, comp) = self.typed_uav(&ins.operands[ui])?;
        let c = self.src(&ins.operands[1], Ty::U)?;
        let (args, cond) = Self::uav_coord(n, d);
        self.open(&[format!("uint4 vmm_c = {c};")]);
        if store {
            let ty = ty_of(comp);
            let v = self.src(&ins.operands[2], ty)?;
            let fence = if self.res.uav_reads.contains(&n) {
                format!(" u{n}.fence();")
            } else {
                String::new()
            };
            self.line(&format!(
                "if ({cond}) {{ u{n}.write({v}, {args});{fence} }}"
            ));
        } else {
            let swz = match ins.operands[2].select {
                Select::Swizzle(s) => {
                    format!(".{}", s.iter().map(|c| lane(*c)).collect::<String>())
                }
                _ => String::new(),
            };
            let v = if self.opts.msl.has(MslOpt::SPECLOAD) {
                let (args, cond) = Self::uav_coord_clamped(n, d);
                format!("select({}, u{n}.read({args}), {cond}){swz}", zero(comp))
            } else {
                format!("(({cond}) ? u{n}.read({args}) : {}){swz}", zero(comp))
            };
            self.store(&ins.operands[0], &v, ty_of(comp), ins.saturate)?;
        }
        self.close();
        Ok(())
    }

    /// atomic_* and imm_atomic_* on raw/structured UAVs, TGSM or typed UAVs.
    pub(super) fn atomic(&mut self, ins: &Instruction) -> Result<()> {
        let name = ins.op.name;
        let imm = name.starts_with("imm_");
        let op = name
            .trim_start_matches("imm_")
            .trim_start_matches("atomic_");
        if matches!(op, "alloc" | "consume") {
            if !self.opts.append_consume {
                return unsupported(format!(
                    "{name} (append/consume counters need a hidden counter buffer; not implemented)"
                ));
            }
            let n = ins
                .operands
                .get(1)
                .filter(|o| o.ty == reg::UNORDERED_ACCESS_VIEW)
                .ok_or_else(|| TranslateError::Malformed(format!("{name} target")))
                .and_then(|o| Self::reg_index(o, 0))?;
            if !self.res.uav_counters.contains(&n) {
                return Err(TranslateError::Malformed(format!("{name} target u{n}")));
            }
            let e = if op == "alloc" {
                format!("atomic_fetch_add_explicit(uc{n}, 1u, memory_order_relaxed)")
            } else {
                format!("atomic_fetch_sub_explicit(uc{n}, 1u, memory_order_relaxed) - 1u")
            };
            self.open(&[format!("uint vmm_r = {e};")]);
            self.store(&ins.operands[0], "uint4(vmm_r)", Ty::U, false)?;
            self.close();
            return Ok(());
        }
        let base = usize::from(imm);
        let target = &ins.operands[base];
        let addr = &ins.operands[base + 1];
        let vals: Vec<String> = ins.operands[base + 2..]
            .iter()
            .map(|o| self.src(o, Ty::U).map(|s| format!("({s}).x")))
            .collect::<Result<_>>()?;
        let signed = matches!(op, "imax" | "imin");
        let (fname, cmp) = match op {
            "and" => ("and", false),
            "or" => ("or", false),
            "xor" => ("xor", false),
            "iadd" => ("add", false),
            "imax" | "umax" => ("max", false),
            "imin" | "umin" => ("min", false),
            "exch" => ("exchange", false),
            "cmp_store" | "cmp_exch" => ("cmp", true),
            o => return unsupported(format!("atomic {o}")),
        };
        let mut decls = Vec::new();
        let typed_target =
            target.ty == reg::UNORDERED_ACCESS_VIEW && self.typed_uav(target).is_ok();
        let mem_target = if typed_target {
            None
        } else {
            Some(self.mem(target)?)
        };
        let (cond, typed) = if typed_target {
            let (n, d, comp) = self.typed_uav(target)?;
            if comp == "float" {
                return unsupported("atomics on a float typed UAV");
            }
            if signed != (comp == "int") && matches!(fname, "max" | "min") {
                return unsupported(format!("{name} on a {comp} typed UAV (signedness differs)"));
            }
            let c = self.src(addr, Ty::U)?;
            decls.push(format!("uint4 vmm_c = {c};"));
            let (args, cond) = Self::uav_coord(n, d);
            (cond, Some((n, args, comp)))
        } else {
            let m = mem_target
                .as_ref()
                .ok_or_else(|| TranslateError::Malformed("atomic target".into()))?;
            if m.space.is_none() {
                return Err(TranslateError::Malformed(
                    "atomic on a read-only resource".into(),
                ));
            }
            // structured atomics address (index, byte offset) in .xy
            let mut a = addr.clone();
            let off = if m.stride != 0 && addr.imm.len() >= 2 {
                // An immediate address (`l(index, offset, ...)`): split into scalars.
                let mut o = addr.clone();
                o.components = 1;
                o.select = Select::None;
                o.imm = vec![addr.imm[1]];
                a.components = 1;
                a.select = Select::None;
                a.imm = vec![addr.imm[0]];
                Some(o)
            } else if m.stride != 0 {
                let Select::Swizzle(s) = addr.select else {
                    return Err(TranslateError::Malformed(
                        "structured atomic address needs two components".into(),
                    ));
                };
                let mut o = addr.clone();
                o.select = Select::Swizzle([s[1]; 4]);
                a.select = Select::Swizzle([s[0]; 4]);
                Some(o)
            } else {
                None
            };
            let (d, ok) = self.address(m, &a, off.as_ref())?;
            decls.extend(d);
            (ok(0), None)
        };
        let m_name = mem_target;
        decls.push(format!(
            "uint vmm_v = {};",
            vals.last().cloned().unwrap_or_default()
        ));
        if cmp {
            decls.push(format!(
                "uint vmm_k = {};",
                vals.first().cloned().unwrap_or_default()
            ));
        }
        decls.push("uint vmm_r = 0u;".into());
        self.open(&decls);
        let body = match (&typed, &m_name) {
            (Some((n, args, comp)), _) => {
                let t = if *comp == "int" { "int" } else { "uint" };
                if cmp {
                    format!(
                        "vec<{t}, 4> vmm_e = vec<{t}, 4>(as_type<{t}>(vmm_k)); while (!u{n}.atomic_compare_exchange_weak({args}, &vmm_e, vec<{t}, 4>(as_type<{t}>(vmm_v))) && as_type<uint>(vmm_e.x) == vmm_k) {{}} vmm_r = as_type<uint>(vmm_e.x);"
                    )
                } else {
                    let f = if fname == "exchange" {
                        "atomic_exchange".to_string()
                    } else {
                        format!("atomic_fetch_{fname}")
                    };
                    format!("vmm_r = as_type<uint>(u{n}.{f}({args}, as_type<{t}>(vmm_v)).x);")
                }
            }
            (None, Some(m)) => {
                let space = m.space.unwrap_or("device");
                let (at, t) = if signed {
                    ("atomic_int", "int")
                } else {
                    ("atomic_uint", "uint")
                };
                let p = format!("({space} {at} *)&{}[vmm_a]", m.name);
                if cmp {
                    format!(
                        "uint vmm_e = vmm_k; while (!atomic_compare_exchange_weak_explicit(({space} atomic_uint *)&{}[vmm_a], &vmm_e, vmm_v, memory_order_relaxed, memory_order_relaxed) && vmm_e == vmm_k) {{}} vmm_r = vmm_e;",
                        m.name
                    )
                } else {
                    let f = if fname == "exchange" {
                        "atomic_exchange_explicit".to_string()
                    } else {
                        format!("atomic_fetch_{fname}_explicit")
                    };
                    format!(
                        "vmm_r = as_type<uint>({f}({p}, as_type<{t}>(vmm_v), memory_order_relaxed));"
                    )
                }
            }
            _ => unreachable_err()?,
        };
        self.line(&format!("if ({cond}) {{ {body} }}"));
        if imm {
            self.store(&ins.operands[0], "uint4(vmm_r)", Ty::U, false)?;
        }
        self.close();
        Ok(())
    }

    /// sync: barrier (thread group sync flag) and/or memory fences.
    pub(super) fn sync(&mut self, ins: &Instruction) -> Result<()> {
        let f = ins.controls & 0xf;
        let mut flags = Vec::new();
        if f & 2 != 0 {
            flags.push("mem_flags::mem_threadgroup");
        }
        if f & 0xc != 0 {
            flags.push("mem_flags::mem_device");
            if self
                .res
                .uavs
                .values()
                .any(|u| matches!(u, UavKind::Typed { .. }))
            {
                flags.push("mem_flags::mem_texture");
            }
        }
        let fl = if flags.is_empty() {
            "mem_flags::mem_none".to_string()
        } else {
            flags.join(" | ")
        };
        if f & 1 != 0 {
            if self.kind != ShaderKind::Compute {
                return Err(TranslateError::Malformed(
                    "thread group sync outside a compute shader".into(),
                ));
            }
            self.line(&format!("threadgroup_barrier({fl});"));
        } else if !flags.is_empty() {
            let scope = if f & 8 != 0 {
                "thread_scope_device"
            } else {
                "thread_scope_threadgroup"
            };
            self.line(&format!(
                "atomic_thread_fence({fl}, memory_order_seq_cst, {scope});"
            ));
        }
        Ok(())
    }

    /// bufinfo on raw / structured SRVs and UAVs (typed buffers are in resource.rs).
    pub(super) fn mem_bufinfo(&mut self, ins: &Instruction) -> Result<()> {
        let op = &ins.operands[1];
        if op.ty == reg::UNORDERED_ACCESS_VIEW
            && let Ok((n, d, _)) = self.typed_uav(op)
        {
            if d != dim::BUFFER {
                return unsupported("bufinfo on a texture UAV");
            }
            return self.store(
                &ins.operands[0],
                &format!("uint4(u{n}.get_width())"),
                Ty::U,
                false,
            );
        }
        let m = self.mem(op)?;
        let v = if m.stride == 0 {
            format!("uint4({} * 4u)", m.len)
        } else {
            format!("uint4({} / {}u)", m.len, m.stride / 4)
        };
        self.store(&ins.operands[0], &v, Ty::U, false)
    }
}

fn unreachable_err<T>() -> Result<T> {
    Err(TranslateError::Malformed("atomic target".into()))
}

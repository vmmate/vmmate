//! The D3D12 binding model: root signature + descriptor heaps on Metal argument buffers
//! (agreed with d3d12-p1, docs/designs/dxil.md "Binding model").
//!
//! Contract (the executor's obligations):
//! - `[[buffer(RootLayout::arg_buffer_index)]]` (default 0): the root arguments, parameters in
//!   root-signature order at `RootParam` byte offsets: root constants as 4-byte values, root
//!   CBV / SRV / UAV as a u64 GPU address, descriptor tables as a u32 heap index (the table's
//!   first descriptor) in an 8-byte slot. Every parameter is 8-byte aligned.
//! - `[[buffer(RootLayout::heaps_index)]]` (default 1): `VmmHeaps { u64 res; u64 smp; u32
//!   res_count; u32 smp_count; }`, the GPU addresses and record counts of the shader-visible
//!   CBV/SRV/UAV heap and sampler heap. Each heap has at least one record (a null descriptor),
//!   since out-of-range indices are clamped into the heap.
//! - Heap records are 32 bytes (the executor's layout, vmmate-gpu `dheap`):
//!   - raw / structured buffers: u64 GPU address at 0, u32 size in bytes at 8, u32 stride at
//!     12, a UAV's counter address (u64) at 16;
//!   - textures, typed buffers (texture-buffer views), UAV textures: `MTLResourceID` (u64) at
//!     24 (a buffer view's record holds both halves: the declaration picks one);
//!   - CBVs: u64 GPU address at 0, u32 size in bytes at 8;
//!   - samplers: `MTLResourceID` at 0 (created with `supportArgumentBuffers`).
//! - Static samplers: program-scope `constexpr sampler`s where MSL can express them
//!   (`vmmate_dxbc::msl::root::constexpr_sampler`), otherwise `[[sampler(StaticSampler::slot)]]`.
//! - Fixed indices: `vmmate_dxbc::msl::bindidx` (shared with vmmate-dxbc and the executor).
//!
//! D3D12 rules kept: table and heap accesses are clamped into the heap (never out of the heap's
//! memory); raw / structured buffer accesses through records are bounds-checked against the
//! record's size; root descriptors (no size) are not, as D3D12 defines.

use std::fmt::Write as _;

use vmmate_dxbc::msl::root::RootLoc;

use super::res::{Handle, RootLayout};
use super::{Gen, Result, malformed, unsupported};
use crate::Error;
use crate::container::ShaderKind;
use crate::ir::ValueId;
use crate::meta::{ResClass, ResKind, Resource};

/// D3D12_SHADER_VISIBILITY.
mod vis {
    pub const ALL: u32 = 0;
    pub const VERTEX: u32 = 1;
    pub const GEOMETRY: u32 = 4;
    pub const PIXEL: u32 = 5;
    pub const AMPLIFICATION: u32 = 6;
    pub const MESH: u32 = 7;
}

pub(super) fn visible(v: u32, k: ShaderKind) -> bool {
    match k {
        ShaderKind::Compute => true,
        ShaderKind::Vertex => v == vis::ALL || v == vis::VERTEX,
        ShaderKind::Pixel => v == vis::ALL || v == vis::PIXEL,
        ShaderKind::Amplification => v == vis::ALL || v == vis::AMPLIFICATION,
        ShaderKind::Mesh => v == vis::ALL || v == vis::MESH,
        ShaderKind::Geometry => v == vis::ALL || v == vis::GEOMETRY,
        _ => v == vis::ALL,
    }
}

impl Gen<'_> {
    fn layout(&self) -> Result<&RootLayout> {
        match &self.opts.binding {
            super::Binding::Root(l) => Ok(l),
            super::Binding::Slots | super::Binding::SlotMap(_) => {
                malformed("not the root binding model")
            }
        }
    }

    /// The root-signature declarations: the root argument struct, the heaps record, record types.
    pub(super) fn declare_root(&mut self) -> Result<()> {
        let l = self.layout()?.clone();
        let types = vmmate_dxbc::msl::root::root_struct_msl(&l).map_err(Error::Malformed)?;
        self.root_types.push_str(&types);
        self.declare_heap_records();
        self.params.push(format!(
            "constant VmmRoot &vmm_root [[buffer({})]]",
            l.arg_buffer_index
        ));
        self.params.push(format!(
            "constant VmmHeaps &vmm_heaps [[buffer({})]]",
            l.heaps_index
        ));
        let mut declared = std::collections::BTreeSet::new();
        for st in &l.static_samplers {
            // one per (space, register) visible to this stage (two static samplers may share
            // a register for different stages; locate picks the visible one)
            if !visible(st.visibility, self.kind) || !declared.insert((st.space, st.reg)) {
                continue;
            }
            match st.constexpr_args() {
                Some(args) => {
                    let _ = writeln!(
                        self.root_types,
                        "constexpr sampler vmm_ss{}_{}({args});\n",
                        st.space, st.reg
                    );
                }
                None => self.params.push(format!(
                    "sampler vmm_ss{}_{} [[sampler({})]]",
                    st.space, st.reg, st.slot
                )),
            }
        }
        Ok(())
    }

    /// The heap record structs (32 bytes each; textures get theirs from `tex_record`).
    pub(super) fn declare_heap_records(&mut self) {
        self.root_types
            .push_str(vmmate_dxbc::msl::root::HEAP_RECORDS_MSL);
    }

    /// A handle for a resource of a slot map's heap range (d3d12.md 12.19): record
    /// `vmm_ha.base[table] + off + (index - lower)` of the stage's heap, the array index
    /// clamped into a bounded range's `room` and the record index into the heap (index
    /// `count` is the executor's null record). The sum is 64-bit: a base of `u32::MAX` (a
    /// table outside a mirrored heap) or a wrapped index lands on the null record.
    #[allow(
        clippy::too_many_arguments,
        reason = "the heap range's properties, one per field"
    )]
    pub(super) fn slot_heap_handle(
        &mut self,
        r: ValueId,
        res: &Resource,
        index: ValueId,
        table: u32,
        off: u32,
        room: u32,
        depth: bool,
    ) -> Result<Handle> {
        let rel = match self.const_int(index) {
            Some(c) => {
                let k = c.saturating_sub(i64::from(res.lower));
                if k < 0 || (room != u32::MAX && k >= i64::from(room)) {
                    return malformed("constant resource index outside its range");
                }
                // past u32 (unbounded ranges): lands on the null record below
                format!("{}u", k.min(i64::from(u32::MAX)))
            }
            None => {
                let e = self.val(index)?;
                let rel = format!("(uint({e}) - {}u)", res.lower);
                if room == u32::MAX {
                    rel
                } else {
                    format!("min({rel}, {}u)", room.saturating_sub(1))
                }
            }
        };
        let (heap, cnt) = if res.class == ResClass::Sampler {
            ("vmm_ha.smp", "vmm_ha.smp_count")
        } else {
            ("vmm_ha.res", "vmm_ha.res_count")
        };
        let v = format!("vmm_h{r}");
        self.locals.push(format!("uint {v};"));
        self.line(&format!(
            "{v} = uint(min(ulong(vmm_ha.base[{table}]) + ulong({off}u) + ulong({rel}), ulong({cnt})));"
        ));
        let coherent = super::res::coherent_uav(res);
        self.heap_handle(
            &v, heap, res.class, res.kind, res.comp, res.stride, depth, coherent,
        )
    }

    /// A record struct holding a texture type; returns its name.
    pub(super) fn tex_record(&mut self, ty: &str) -> String {
        vmmate_dxbc::msl::root::tex_record(&mut self.root_types, ty)
    }

    fn locate(&mut self, r: &Resource) -> Result<RootLoc> {
        let layout = self.layout()?;
        let kind = self.kind;
        let vis = |v| visible(v, kind);
        if let Some(loc) =
            vmmate_dxbc::msl::root::locate(layout, r.class, r.space, r.lower, r.size, &vis)
        {
            let clamped = r.size == u32::MAX
                && vmmate_dxbc::msl::root::clamps_unbounded(
                    layout, r.class, r.space, r.lower, &vis,
                );
            if clamped {
                self.root_clamped = self.root_clamped.saturating_add(1);
            }
            return Ok(loc);
        }
        let msg = if vmmate_dxbc::msl::root::splits_table(
            layout, r.class, r.space, r.lower, r.size, &vis,
        ) {
            "spans non-contiguous root table ranges"
        } else {
            "is not in the root signature"
        };
        unsupported(format!(
            "{:?} register {} space {} {msg}",
            r.class, r.lower, r.space
        ))
    }

    /// A handle for a declared resource (createHandle / createHandleFromBinding).
    pub(super) fn root_handle(
        &mut self,
        r: ValueId,
        res: &Resource,
        index: ValueId,
        usage_depth: bool,
    ) -> Result<Handle> {
        let loc = self.locate(res)?;
        // the array index within the resource's range
        let const_rel = self
            .const_int(index)
            .map(|c| c.saturating_sub(i64::from(res.lower)));
        let rel = match self.const_int(index) {
            Some(c) => {
                let k = c.saturating_sub(i64::from(res.lower));
                if k < 0 {
                    return malformed("resource index below the range");
                }
                format!("{k}u")
            }
            None => {
                let e = self.val(index)?;
                format!("(uint({e}) - {}u)", res.lower)
            }
        };
        match loc {
            RootLoc::Constants { param: p, num } => Ok(Handle {
                class: ResClass::Cbv,
                kind: ResKind::CBuffer,
                comp: 0,
                stride: 0,
                expr: format!("vmm_root.p{p}"),
                size: None,
                depth: false,
                cb_rows: num.div_ceil(4),
                root_constants: Some(num),
                heap: None,
            }),
            RootLoc::View { param: p } => {
                let expr = if super::res::coherent_uav(res) {
                    format!(
                        "(({}device uint *)vmm_root.p{p})",
                        vmmate_dxbc::msl::COHERENT_BUFFER
                    )
                } else {
                    format!("vmm_root.p{p}")
                };
                Ok(Handle {
                    class: res.class,
                    kind: res.kind,
                    comp: res.comp,
                    stride: res.stride,
                    expr,
                    size: (res.class != ResClass::Cbv).then(|| "0xFFFFFFFFu".to_string()),
                    depth: false,
                    cb_rows: 4096,
                    root_constants: None,
                    heap: None,
                })
            }
            RootLoc::Static { .. } => Ok(Handle {
                class: ResClass::Sampler,
                kind: ResKind::Sampler,
                comp: 0,
                stride: 0,
                expr: format!("vmm_ss{}_{}", res.space, res.lower),
                size: None,
                depth: false,
                cb_rows: 0,
                root_constants: None,
                heap: None,
            }),
            RootLoc::Table {
                param: p,
                base,
                count,
            } => {
                let sampler = res.class == ResClass::Sampler;
                let (heap, cnt) = if sampler {
                    ("vmm_heaps.smp", "vmm_heaps.smp_count")
                } else {
                    ("vmm_heaps.res", "vmm_heaps.res_count")
                };
                let v = format!("vmm_h{r}");
                self.locals.push(format!("uint {v};"));
                let rel = if count != u32::MAX && const_rel != Some(0) {
                    format!("min({rel}, {}u)", count.saturating_sub(1))
                } else {
                    rel
                };
                self.line(&format!(
                    "{v} = vmm_root.p{p} + {base}u + {rel}; {v} = {v} < {cnt} ? {v} : 0u;"
                ));
                self.heap_handle(
                    &v,
                    heap,
                    res.class,
                    res.kind,
                    res.comp,
                    res.stride,
                    usage_depth,
                    super::res::coherent_uav(res),
                )
            }
        }
    }

    /// A handle for heap record `idx` (a local holding a checked index); `coherent`: a
    /// globallycoherent UAV (`super::res::coherent_uav`), read and written device-coherent.
    #[allow(
        clippy::too_many_arguments,
        reason = "the handle's properties, one per field"
    )]
    pub(super) fn heap_handle(
        &mut self,
        idx: &str,
        heap: &str,
        class: ResClass,
        kind: ResKind,
        comp_ty: u32,
        stride: u32,
        depth: bool,
        coherent: bool,
    ) -> Result<Handle> {
        let base = Handle {
            class,
            kind,
            comp: comp_ty,
            stride,
            expr: String::new(),
            size: None,
            depth: false,
            cb_rows: 0,
            root_constants: None,
            heap: Some((heap.to_string(), idx.to_string())),
        };
        let mut h = base;
        match (class, kind) {
            (ResClass::Sampler, _) => {
                h.expr = format!("((device const VmmRecSmp *){heap})[{idx}].s");
            }
            (ResClass::Cbv, _) => {
                let rec = format!("((device const VmmRecCb *){heap})[{idx}]");
                h.expr = format!("{rec}.va");
                h.cb_rows = 4096;
                h.size = Some(format!("{rec}.size"));
            }
            (_, ResKind::RawBuffer | ResKind::StructuredBuffer) => {
                let rec = format!("((device const VmmRecBuf *){heap})[{idx}]");
                h.expr = if coherent {
                    format!(
                        "(({}device uint *){rec}.va)",
                        vmmate_dxbc::msl::COHERENT_BUFFER
                    )
                } else {
                    format!("{rec}.va")
                };
                h.size = Some(format!("{rec}.size"));
            }
            _ => {
                let ty = self.record_texture_type(class, kind, comp_ty, depth, coherent)?;
                let rec = self.tex_record(&ty);
                h.expr = format!("((device const {rec} *){heap})[{idx}].t");
                h.depth = depth;
            }
        }
        Ok(h)
    }

    fn record_texture_type(
        &self,
        class: ResClass,
        kind: ResKind,
        comp_ty: u32,
        depth: bool,
        coherent: bool,
    ) -> Result<String> {
        let access = match (class, coherent) {
            (ResClass::Uav, true) => {
                format!("access::read_write, {}", vmmate_dxbc::msl::COHERENT_TEXTURE)
            }
            (ResClass::Uav, false) => "access::read_write".to_string(),
            _ => String::new(),
        };
        super::res::texture_type(kind, super::res::decl_scalar(kind, comp_ty), depth, &access)
    }

    /// The same heap texture handle declared as a depth texture (comparison sampling).
    pub(super) fn for_compare(&mut self, h: Handle) -> Result<Handle> {
        if h.depth {
            return Ok(h);
        }
        match &h.heap {
            Some((heap, idx)) => {
                let (heap, idx) = (heap.clone(), idx.clone());
                self.heap_handle(&idx, &heap, h.class, h.kind, h.comp, h.stride, true, false)
            }
            None => malformed("comparison sampling of a non-depth declaration"),
        }
    }

    /// `ResourceDescriptorHeap[i]` / `SamplerDescriptorHeap[i]` (SM 6.6): the handle once its
    /// annotation gives the kind.
    pub(super) fn heap_from_props(
        &mut self,
        r: ValueId,
        idx: &str,
        sampler_heap: bool,
        props: ValueId,
    ) -> Result<Handle> {
        let _ = r;
        let val = self.value(props)?;
        let crate::ir::ValueKind::Const(c) = &val.kind else {
            return unsupported("non-constant resource properties");
        };
        let words: Vec<i64> = match c {
            crate::ir::Const::Aggregate(e) => {
                e.iter().map(|x| self.const_int(*x).unwrap_or(0)).collect()
            }
            crate::ir::Const::Null | crate::ir::Const::Undef => vec![0, 0],
            _ => return unsupported("resource properties constant"),
        };
        let d0 = *words.first().unwrap_or(&0) as u32;
        let d1 = *words.get(1).unwrap_or(&0) as u32;
        let kind =
            ResKind::from_u32(d0 & 0xff).ok_or_else(|| Error::Malformed("resource kind".into()))?;
        let is_uav = d0 & (1 << 12) != 0;
        // DxilResourceProperties bit 13: a rasterizer-ordered view
        if is_uav && d0 & (1 << 13) != 0 && self.kind == ShaderKind::Pixel && super::raster_order()
        {
            super::unordered_rov(super::res::ROV_HEAP);
        }
        let class = match kind {
            ResKind::Sampler => ResClass::Sampler,
            ResKind::CBuffer => ResClass::Cbv,
            _ if is_uav => ResClass::Uav,
            _ => ResClass::Srv,
        };
        if sampler_heap != (class == ResClass::Sampler) {
            return malformed("heap kind does not match the resource");
        }
        let (comp_ty, stride) = match kind {
            ResKind::StructuredBuffer => (0, d1),
            ResKind::RawBuffer | ResKind::CBuffer | ResKind::Sampler => (0, 0),
            _ => (d1 & 0xff, 0),
        };
        let args = match self.opts.binding {
            super::Binding::SlotMap(_) => "vmm_ha",
            _ => "vmm_heaps",
        };
        let heap = if sampler_heap {
            format!("{args}.smp")
        } else {
            format!("{args}.res")
        };
        // DxilResourceProperties bit 14: globallycoherent
        let coherent = is_uav && d0 & (1 << 14) != 0 && vmmate_dxbc::msl::coherent();
        self.heap_handle(idx, &heap, class, kind, comp_ty, stride, false, coherent)
    }
}

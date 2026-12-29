//! Protocol 1.1 commands ([`Ext`]): 1D and 3D textures, copies, resolves, mip generation
//! and readback.
//!
//! Transfers arrive outside passes (producer contract); if one comes inside anyway it
//! ends the render encoder like a blit upload does, and the pass resumes with Load.
//!
//! - Texture copies are blits in the batch's command buffer, ordered with the draws
//!   around them. Formats that differ but have the same pixel size (D3D's typeless
//!   families) are copied through a staging buffer in the same blit encoder.
//! - Buffer copies run on the CPU when the source's contents are current (no GPU writes
//!   pending, see `bind::Buf`), the destination renamed when the GPU may still read it
//!   (the same copy-on-write as `UpdateSubresource`); copies involving GPU-written or
//!   view-aliased buffers while the GPU is busy are ordered blits.
//! - Readback is synchronous: it commits and waits for the GPU (the producer is blocked
//!   in Map until the following fence anyway), then copies straight into the shared heap
//!   range. Shared textures are read with getBytes, GPU-only ones (depth) through a
//!   staging buffer, buffers from their CPU-visible contents (no GPU wait needed). The
//!   following `Fence` then finds the GPU idle and is signalled at once, after the bytes
//!   are in place.
//! - `ReadbackMemory` (1.5) does not wait: the GPU copies the texture (or a GPU-written
//!   buffer) straight into the producer's memory (wrapped without a copy for that one
//!   command buffer) and the following `Fence` completes when it has. Buffers whose CPU
//!   contents are current and depth + stencil textures (packed on the CPU) are copied at
//!   once, as `Readback` does.

use crate::exec::{NewTexture, subresource_of, tex_box};
use crate::formats::DsLayout;
use crate::{ExecError, Executor, Heap, Object, bind};
use std::borrow::Cow;
use std::sync::Arc;
use vmmate_gpucmd::cmd::{Box3, ViewKind};
use vmmate_gpucmd::{Data, Ext};
use vmmate_metal::{Aspect, StorageMode, TexBox, Texture, TextureType, image_len_blocks};

const OUTSIDE_HEAP: &str = "data range outside the upload heap";

/// A create's initial bytes (`None` for none; `None` outer when out of the heap's range): read in
/// place when the producer is trusted ([`Executor::heap_trusted`]), else copied out first (the heap
/// is shared with a producer in another process: no double fetch).
fn init_bytes<'h>(d: Data<'h>, heap: &'h [u8], trusted: bool) -> Option<Option<Cow<'h, [u8]>>> {
    if d == Data::None {
        return Some(None);
    }
    let b = d.resolve(heap)?;
    Some(Some(if trusted {
        Cow::Borrowed(b)
    } else {
        Cow::Owned(b.to_vec())
    }))
}

/// A copyable resource.
enum Res {
    Buf(Arc<bind::Buf>),
    Tex(Arc<Texture>),
}

impl Executor {
    fn res(&self, op: u16, id: u32) -> Result<Res, ExecError> {
        match self.objects.get(&id) {
            Some(Object::Buffer(b)) => Ok(Res::Buf(b.clone())),
            Some(Object::Texture(t, _)) => Ok(Res::Tex(t.clone())),
            Some(_) => Err(ExecError::WrongKind {
                op,
                id,
                expected: "buffer or texture",
            }),
            None => Err(ExecError::UnknownId { op, id }),
        }
    }

    /// One 1.1 command.
    pub(crate) fn exec_ext(&mut self, cmd: Ext<'_>, heap: &mut Heap<'_>) -> Result<(), ExecError> {
        let op = cmd.opcode();
        let bad = |what| ExecError::BadValue { op, what };
        let trusted = self.heap_trusted();
        match cmd {
            Ext::CreateTexture1D { id, desc, init } => {
                let slices = desc.array_size;
                if slices == 0 || slices > 2048 {
                    return Err(bad("array size"));
                }
                let t = NewTexture {
                    // 1D textures are 2D textures of height 1 (what the translator binds).
                    ty: if slices == 1 {
                        TextureType::D2
                    } else {
                        TextureType::D2Array
                    },
                    format: desc.format,
                    bind_flags: desc.bind_flags,
                    size: (desc.width, 1, 1),
                    mip_levels: desc.mip_levels,
                    slices,
                    samples: 1,
                    cpu_written: crate::exec::cpu_written(desc.usage, desc.cpu_access),
                    non_default_usage: desc.usage != 0 || desc.cpu_access != 0,
                };
                let init = init_bytes(init, heap.bytes(), trusted).ok_or(bad(OUTSIDE_HEAP))?;
                self.create_texture(op, id, t, init.as_deref(), (0, 0))
            }
            Ext::CreateTexture3D {
                id,
                desc,
                row_pitch,
                depth_pitch,
                init,
            } => {
                let t = NewTexture {
                    ty: TextureType::D3,
                    format: desc.format,
                    bind_flags: desc.bind_flags,
                    size: (desc.width, desc.height, desc.depth),
                    mip_levels: desc.mip_levels,
                    slices: 1,
                    samples: 1,
                    cpu_written: crate::exec::cpu_written(desc.usage, desc.cpu_access),
                    non_default_usage: desc.usage != 0 || desc.cpu_access != 0,
                };
                let init = init_bytes(init, heap.bytes(), trusted).ok_or(bad(OUTSIDE_HEAP))?;
                self.create_texture(op, id, t, init.as_deref(), (row_pitch, depth_pitch))
            }
            Ext::CopyResource { dst, src } => self.copy_resource(op, dst, src),
            Ext::CopySubresourceRegion {
                dst,
                dst_subresource,
                dst_x,
                dst_y,
                dst_z,
                src,
                src_subresource,
                src_box,
            } => match (self.res(op, dst)?, self.res(op, src)?) {
                (Res::Buf(d), Res::Buf(s)) => {
                    if dst_subresource != 0 || src_subresource != 0 {
                        return Err(bad("buffer subresource"));
                    }
                    let (start, end) = match src_box {
                        Some(b) => (u64::from(b.left), u64::from(b.right)),
                        None => (0, s.len),
                    };
                    self.copy_buffer(op, (dst, &d, u64::from(dst_x)), &s, start..end)
                }
                (Res::Tex(d), Res::Tex(s)) => {
                    let (sl, ss) = subresource_of(op, &s, src_subresource)?;
                    let (dl, ds) = subresource_of(op, &d, dst_subresource)?;
                    let b = tex_box(op, &s, sl, src_box)?;
                    let ((s, d), prop) = if !self.tbdr.lazy_depth.is_empty()
                        && (self.tbdr.lazy_depth.is_lazy(crate::tbdr::spec_id(&s))
                            || self.tbdr.lazy_depth.is_lazy(crate::tbdr::spec_id(&d)))
                    {
                        // Validate box bounds, sample count, dimensionality, and non-overlap
                        // before promoting any lazy texture (M1).
                        let dst_origin = (dst_x, dst_y, dst_z);
                        s.check_box(sl, ss, b)
                            .map_err(|_| bad("source box outside the subresource"))?;
                        d.check_box(dl, ds, (dst_origin, b.1))
                            .map_err(|_| bad("destination box outside the subresource"))?;
                        if s.samples() != d.samples() {
                            return Err(ExecError::Unsupported {
                                op,
                                what: "copies between incompatible formats",
                            });
                        }
                        let is_3d = |t: &Texture| t.texture_type() == TextureType::D3;
                        if is_3d(&s) != is_3d(&d) {
                            return Err(ExecError::Unsupported {
                                op,
                                what: "copies between incompatible formats",
                            });
                        }
                        if s.raw() == d.raw()
                            && (sl, ss) == (dl, ds)
                            && boxes_overlap(b, dst_origin)
                        {
                            return Err(ExecError::Unsupported {
                                op,
                                what: "overlapping copies within a multisampled, compressed or \
                                       depth-stencil subresource",
                            });
                        }
                        self.prepare_lazy_depth_copy_sub(
                            op,
                            (src, s, (sl, ss), b),
                            (dst, d, (dl, ds), dst_origin),
                        )?
                    } else {
                        ((s, d), None)
                    };
                    self.copy_texture(
                        op,
                        (&s, (sl, ss), b),
                        (&d, (dl, ds), (dst_x, dst_y, dst_z)),
                    )?;
                    if let Some((spid, dpid)) = prop {
                        self.tbdr.lazy_depth.propagate_copy_subresource(
                            spid,
                            (sl, ss),
                            dpid,
                            (dl, ds),
                        );
                    }
                    Ok(())
                }
                _ => Err(bad("copy between a buffer and a texture")),
            },
            Ext::ResolveSubresource {
                dst,
                dst_subresource,
                src,
                src_subresource,
                format,
            } => {
                let (mut d, _) = self.texture(op, dst)?;
                let (s, _) = self.texture(op, src)?;
                if s.samples() < 2 || d.samples() != 1 {
                    return Err(bad(
                        "resolve needs a multisampled source and a plain target",
                    ));
                }
                if src_subresource != 0 {
                    return Err(bad("texture subresource"));
                }
                let target = subresource_of(op, &d, dst_subresource)?;
                // Typeless resources resolve as `format`; both store the same Metal format
                // here (views of multisampled textures are never reinterpreted).
                let as_format = crate::formats::pixel_format(format);
                let metal = |msg| ExecError::Metal { op, msg };
                // Under `VMMATE_GPU_LAZY_DEPTH=1` (v1: `samples == 1` only), an MSAA D24S8/D32S8
                // source is `Depth32FloatStencil8` while its 1x resolve target may still be lazy
                // `Depth32Float`. Validate resolve format and extents before promoting `d` (M1);
                // conversely reject resolving a non-stencil MSAA `Depth32Float` into a lazy
                // depth-stencil target (matching default-off where `d` is `Depth32FloatStencil8`).
                if !self.tbdr.lazy_depth.is_empty()
                    && self.tbdr.lazy_depth.is_lazy(crate::tbdr::spec_id(&d))
                {
                    if !s.format().has_stencil() || as_format.is_some_and(|f| f != s.format()) {
                        return Err(ExecError::Unsupported {
                            op,
                            what: "resolves between different formats",
                        });
                    }
                    if d.level_size(target.0) != (s.width(), s.height()) {
                        return Err(metal("resolve between different sizes".into()));
                    }
                    d = self.upgrade_depth_stencil_arc(
                        op,
                        d,
                        vmmate_gpucmd::lazydepth::UpgradeReason::Resolve,
                        false,
                    )?;
                }
                if s.format() != d.format() || as_format.is_some_and(|f| f != s.format()) {
                    return Err(ExecError::Unsupported {
                        op,
                        what: "resolves between different formats",
                    });
                }
                self.note_break(crate::tbdr::BreakCause::Resolve);
                self.command_buffer()
                    .resolve(&s, &d, target)
                    .map_err(metal)?;
                self.bind.encoder_changed();
                Ok(())
            }
            Ext::GenerateMips { view } => {
                let t = self.view_texture(op, view, ViewKind::ShaderResource)?;
                let unsupported = |_| ExecError::Unsupported {
                    op,
                    what: "mip generation for this format",
                };
                self.note_break(crate::tbdr::BreakCause::CopyBlit);
                self.command_buffer()
                    .blit()
                    .generate_mipmaps(&t)
                    .map_err(unsupported)?;
                Ok(())
            }
            Ext::Readback {
                resource,
                subresource,
                src_box,
                offset,
                len,
                row_pitch,
                depth_pitch,
            } => self.readback(
                op,
                (resource, subresource, src_box),
                heap,
                (offset, len),
                (row_pitch, depth_pitch),
            ),
            // protocol 1.19 descriptor heaps (bindless, `dheap`, d3d12.md 12.18-12.20)
            Ext::DescriptorHeap {
                id,
                count,
                samplers,
            } => self.descriptor_heap(op, id, count, samplers),
            Ext::HeapWrite {
                heap: h,
                first,
                entries,
            } => {
                let words: Vec<u32> = entries.iter().collect();
                self.heap_write(op, h, first, &words)
            }
            Ext::HeapTables {
                stage,
                res,
                smp,
                bases,
            } => {
                let b: Vec<u32> = bases.iter().collect();
                self.heap_tables(op, stage, res, smp, &b)
            }
            Ext::PresentRegion {
                left,
                top,
                right,
                bottom,
            } => {
                self.present_region = Some([left, top, right, bottom]);
                Ok(())
            }
            Ext::CreateUnorderedAccessView { .. }
            | Ext::SetComputeShader { .. }
            | Ext::SetUnorderedAccessViews { .. }
            | Ext::Dispatch { .. }
            | Ext::DispatchIndirect { .. }
            | Ext::ClearUnorderedAccessView { .. }
            | Ext::CopyStructureCount { .. }
            | Ext::UavCounter { .. } => self.exec_compute(cmd),
            Ext::BufferMemory { .. } | Ext::ReadbackMemory { .. } if self.foreign_producer => {
                Err(ExecError::BadValue {
                    op,
                    what: "producer memory is not reachable from the GPU process",
                })
            }
            Ext::BufferMemory { buffer, addr, len } => self.buffer_memory(op, buffer, addr, len),
            Ext::SetGeometryShader { shader } => self.set_geometry_shader(op, shader),
            Ext::SetTessShaders { hs, ds } => self.set_tess_shaders(op, hs, ds),
            Ext::DispatchMesh {
                amplification,
                x,
                y,
                z,
                buffer,
                offset,
            } => {
                let r = self.dispatch_mesh(op, amplification, [x, y, z], (buffer, offset));
                self.fg_count_draw();
                r
            }
            Ext::Upscale {
                context,
                color,
                depth,
                motion,
                exposure,
                reactive,
                output,
                params,
            } => self.upscale(
                op,
                context,
                (color, depth, motion),
                (exposure, reactive, output),
                params,
            ),
            Ext::GammaRamp { hwnd, ramp } => self.set_gamma(hwnd, &ramp),
            Ext::HdrOutput { hwnd, space, meta } => self.set_hdr(hwnd, space, &meta),
            // (taken before exec_ext by the drain; here for completeness)
            c @ (Ext::QueueLane { .. } | Ext::LaneSignal { .. } | Ext::LaneWait { .. }) => {
                self.exec_lane(c)
            }
            // D3D12 native lists (`d12n::glue`): Unsupported without the native side
            c @ (Ext::ListClosed { .. }
            | Ext::Execute12 { .. }
            | Ext::AllocReset { .. }
            | Ext::RootSig12 { .. }
            | Ext::Pso12 { .. }
            | Ext::Va12 { .. }) => self.exec_ext12(op, c),
            Ext::CreateStreamOutput {
                id,
                shader,
                rasterize,
                strides,
                entries,
            } => {
                let e: Vec<(u8, u8, u8, u8)> = entries
                    .iter()
                    .map(|e| (e.register, e.lane, e.count, e.slot))
                    .collect();
                self.create_stream_output(op, id, shader, rasterize, strides, &e)
            }
            Ext::SetStreamOutputTargets { buffers, offsets } => {
                if self.bind.so12.take().is_some() {
                    self.bind.pipe_dirty = true;
                }
                self.set_so_targets(op, buffers, offsets)
            }
            Ext::DrawAuto => {
                let r = self.draw_auto(op);
                self.fg_count_draw();
                r
            }
            Ext::Occlusion(o) => self.occlusion(op, o),
            Ext::DrawIndirect { buffer, offset } => {
                let r = self.draw_indirect(op, buffer, offset, false);
                self.fg_count_draw();
                r
            }
            Ext::IndirectCount {
                buffer,
                offset,
                index,
                work,
            } => self.indirect_count(op, buffer, offset, index, work),
            Ext::DrawIndexedIndirect { buffer, offset } => {
                let r = self.draw_indirect(op, buffer, offset, true);
                self.fg_count_draw();
                r
            }
            Ext::BufferVa { buffer, va, len } => self.buffer_va(op, buffer, va, len),
            Ext::IndirectCall {
                args,
                first,
                stride,
                n,
                at,
                ops,
            } => {
                let ops: Vec<u32> = ops.iter().collect();
                self.indirect_call(op, args, first, stride, n, at, &ops)
            }
            Ext::IndirectCallEnd => {
                self.end_indirect_call();
                Ok(())
            }
            Ext::ShaderReplay => self.shader_replay(),
            Ext::ShareTexture { .. } | Ext::OpenSharedTexture { .. } if self.foreign_producer => {
                Err(ExecError::Unsupported {
                    op,
                    what: "shared textures in the GPU process (keys would cross processes)",
                })
            }
            Ext::ShareTexture { id, key } => {
                let (mut t, format) = self.texture(op, id)?;
                if !self.tbdr.lazy_depth.is_empty()
                    && self.tbdr.lazy_depth.is_lazy(crate::tbdr::spec_id(&t))
                {
                    t = self.upgrade_depth_stencil_arc(
                        op,
                        t,
                        vmmate_gpucmd::lazydepth::UpgradeReason::Share,
                        false,
                    )?;
                }
                self.tbdr.clear_elide_pin(&t);
                crate::shared::SHARED.share(key, &t, format);
                Ok(())
            }
            Ext::OpenSharedTexture { id, key } => {
                self.fresh(op, id)?;
                let (t, format) = crate::shared::SHARED.open(key).ok_or(ExecError::BadValue {
                    op,
                    what: "no texture shared under this key",
                })?;
                self.tbdr.clear_elide_pin(&t);
                self.objects.insert(id, Object::Texture(t, format));
                self.n12_texture(id);
                Ok(())
            }
            Ext::ImportSurface { .. } if self.foreign_producer => Err(ExecError::Unsupported {
                op,
                what: "IOSurface import in the GPU process (needs the mach-port transfer)",
            }),
            Ext::ImportSurface {
                luma,
                chroma,
                format,
                width,
                height,
                surface,
            } => self.import_surface(op, [luma, chroma], format, (width, height), surface),
            Ext::ReadStreamOutputStatistics { offset } => self.read_so_statistics(op, heap, offset),
            Ext::Timestamp {
                kind,
                target,
                offset,
            } => self.timestamp(op, (kind, target, offset), heap),
            Ext::SetStreamOutputTargets12 {
                buffers,
                offsets,
                sizes,
                filled,
                filled_offsets,
            } => self.set_so_targets12(op, (buffers, offsets, sizes), (filled, filled_offsets)),
            Ext::StreamOutputQuery { buffer, offset } => self.so_query(op, buffer, offset),
            Ext::ResolveStreamOutputQueries {
                src,
                src_offset,
                count,
                dst,
                dst_offset,
                zero,
            } => self.resolve_so_queries(op, (src, src_offset), count, (dst, dst_offset), zero),
            // hints: never an error (a bad id or an unknown format just builds nothing)
            Ext::PrewarmPipeline { state } => {
                self.prewarm_pipeline_hint(op, &state);
                Ok(())
            }
            Ext::PrewarmCompute { shader } => {
                self.prewarm_compute_hint(op, shader);
                Ok(())
            }
            Ext::ViewSwizzle { view, swizzle } => {
                self.view_swizzle = Some((view, swizzle));
                Ok(())
            }
            Ext::CreateHeap { id, size, textures } => self.create_heap(op, id, size, textures),
            Ext::TilePool { id, size, heap } => self.tile_pool(op, id, size, heap),
            Ext::ReserveTexture {
                resource,
                tile_w,
                tile_h,
                packed_mip,
            } => {
                self.reserve_texture(resource, (tile_w, tile_h), packed_mip);
                Ok(())
            }
            Ext::TileMappings {
                resource,
                pool,
                runs,
            } => self.tile_mappings(resource, pool, runs.iter()),
            Ext::Discard { id } => {
                self.discard(id);
                Ok(())
            }
            Ext::PersistPass { persist } => self.apply_persist_pass(op, persist),
            Ext::CbSlab { buffer } => {
                let b = self.buffer(op, buffer)?;
                b.set_cb_slab();
                Ok(())
            }
            Ext::ResolveHint {
                src,
                dst,
                dst_subresource,
            } => {
                self.tbdr.hint = Some((src, dst, dst_subresource));
                Ok(())
            }
            // (sent only to a consumer whose hello carries DEPTH_BOUNDS; range checked by
            // the decoder)
            Ext::DepthBounds { min, max } => {
                self.bind.set_depth_bounds(min, max);
                Ok(())
            }
            // (slots checked by the decoder)
            Ext::VertexBufferSizes { start_slot, sizes } => {
                for (i, size) in sizes.iter().enumerate() {
                    self.bind.set_vb_size(start_slot as usize + i, size);
                }
                Ok(())
            }
            Ext::Place {
                resource,
                heap,
                offset,
                size,
            } => {
                self.placement = Some((resource, heap, offset, size));
                Ok(())
            }
            Ext::CopyBufferToTexture {
                dst,
                dst_subresource,
                dst_box,
                src,
                offset,
                row_pitch,
                depth_pitch,
            } => self.copy_buffer_to_texture(
                op,
                (dst, dst_subresource, dst_box),
                (src, offset),
                (row_pitch, depth_pitch),
            ),
            Ext::ReadbackMemory {
                resource,
                subresource,
                src_box,
                addr,
                len,
                row_pitch,
                depth_pitch,
            } => self.readback_memory(
                op,
                (resource, subresource, src_box),
                (addr, len),
                (row_pitch, depth_pitch),
            ),
        }
    }

    /// The texture behind view `id` of `kind`.
    fn view_texture(&self, op: u16, id: u32, kind: ViewKind) -> Result<Arc<Texture>, ExecError> {
        match self.objects.get(&id) {
            Some(Object::View(v)) if v.kind == kind => Ok(v.texture.clone()),
            Some(_) => Err(ExecError::WrongKind {
                op,
                id,
                expected: "shader resource view",
            }),
            None => Err(ExecError::UnknownId { op, id }),
        }
    }

    fn copy_resource(&mut self, op: u16, dst: u32, src: u32) -> Result<(), ExecError> {
        let bad = |what| ExecError::BadValue { op, what };
        match (self.res(op, dst)?, self.res(op, src)?) {
            (Res::Buf(d), Res::Buf(s)) => {
                if d.len != s.len {
                    return Err(bad("CopyResource between buffers of different sizes"));
                }
                self.copy_buffer(op, (dst, &d, 0), &s, 0..s.len)
            }
            (Res::Tex(d), Res::Tex(s)) => {
                // Same size in blocks: a block-compressed texture and an uncompressed one
                // whose texels are as large as its blocks have one texel per block.
                let (se, de) = (s.format().block_dim(), d.format().block_dim());
                let blocks = |t: &Texture, e: u32| {
                    let (w, h, z) = t.level_extent(0);
                    (w.div_ceil(e), h.div_ceil(e), z)
                };
                let same = d.texture_type() == s.texture_type()
                    && blocks(&d, de) == blocks(&s, se)
                    && d.levels() == s.levels()
                    && d.slices() == s.slices()
                    && d.samples() == s.samples();
                if !same {
                    return Err(bad("CopyResource between different textures"));
                }
                let ((s, d), prop) = self.prepare_lazy_depth_copy_all(op, (src, s), (dst, d))?;
                for slice in 0..s.slices() {
                    for level in 0..s.levels() {
                        let b = ((0, 0, 0), s.level_extent(level));
                        let sub = (level, slice);
                        self.copy_texture(op, (&s, sub, b), (&d, sub, (0, 0, 0)))?;
                    }
                }
                if let Some((spid, dpid)) = prop {
                    self.tbdr.lazy_depth.propagate_copy_all(spid, dpid);
                }
                Ok(())
            }
            _ => Err(bad("copy between a buffer and a texture")),
        }
    }

    /// Copies `range` of buffer `src` to byte `at` of buffer `dst` (id `dst_id`) on the
    /// CPU (renaming `dst` if the GPU may still read it).
    pub(crate) fn copy_buffer(
        &mut self,
        op: u16,
        (dst_id, dst, at): (u32, &Arc<bind::Buf>, u64),
        src: &bind::Buf,
        range: std::ops::Range<u64>,
    ) -> Result<(), ExecError> {
        let bad = |what| ExecError::BadValue { op, what };
        let n = range.end.checked_sub(range.start).filter(|&n| n > 0);
        let (Some(n), true) = (n, range.end <= src.len) else {
            return Err(bad("buffer copy source range"));
        };
        if at.checked_add(n).is_none_or(|end| end > dst.len) {
            return Err(bad("buffer copy destination range"));
        }
        // GPU-written source or a destination the CPU cannot write in place (views alias
        // it, producer memory that must not be renamed, or GPU writes pending) while the GPU is busy: an ordered blit.
        self.retire();
        let pending = |b: &bind::Buf| b.last_gpu_write() > self.completed;
        let read_pending = src.last_gpu_write_for_read() > self.completed;
        if self.gpu_busy() && (read_pending || pending(dst) || dst.is_pinned() || dst.external) {
            let serial = self.encoding_serial();
            let metal = |msg| ExecError::Metal { op, msg };
            // one buffer, overlapping ranges (D3D11 CopyWithOverlap): Metal blits need
            // disjoint regions, so through staging in the same blit encoder
            let staging =
                if std::ptr::eq(Arc::as_ptr(dst), src) && ranges_overlap(range.start, at, n) {
                    Some(self.device.new_buffer(n as usize).map_err(metal)?)
                } else {
                    None
                };
            self.note_break(crate::tbdr::BreakCause::CopyBlit);
            let e = self.command_buffer().blit();
            match &staging {
                Some(s) => {
                    e.copy_buffer(&src.buffer, range.start as usize, s, 0, n as usize)
                        .map_err(metal)?;
                    e.copy_buffer(s, 0, &dst.buffer, at as usize, n as usize)
                        .map_err(metal)?;
                }
                None => e
                    .copy_buffer(
                        &src.buffer,
                        range.start as usize,
                        &dst.buffer,
                        at as usize,
                        n as usize,
                    )
                    .map_err(metal)?,
            }
            dst.blit_writes(serial);
            self.stats.blit_buffer_updates += 1;
            vmmate_bstats::unix::add(vmmate_bstats::col::BLIT_BUSY_COPIES, 1);
            return Ok(());
        }
        self.cpu_current(op, src, crate::SyncCause::Other)?;
        let mut bytes = vec![0u8; n as usize];
        src.buffer
            .read(range.start as usize, &mut bytes)
            .map_err(|msg| ExecError::Metal { op, msg })?;
        self.update_buffer(op, dst_id, dst, at as usize, &bytes)
    }

    /// Copies box `b` of `src`'s (level, slice) to `origin` of `dst`'s (level, slice), as
    /// a blit. Different formats of one pixel size (typeless families) go through a
    /// staging buffer.
    fn copy_texture(
        &mut self,
        op: u16,
        (src, src_sub, b): (&Texture, (u32, u32), TexBox),
        (dst, dst_sub, origin): (&Texture, (u32, u32), (u32, u32, u32)),
    ) -> Result<(), ExecError> {
        let bad = |what| ExecError::BadValue { op, what };
        let metal = |msg| ExecError::Metal { op, msg };
        // skip-draw: a copy into a texture the app reads back (a staging texture) makes the
        // source one too (the readback mark moves to the render target; found after the fact)
        if self.skip.marked(dst) {
            self.skip.mark_readback(src);
        }
        src.check_box(src_sub.0, src_sub.1, b)
            .map_err(|_| bad("copy box outside the source subresource"))?;
        let (sf, df) = (src.format(), dst.format());
        if sf.block_dim() != df.block_dim()
            && sf.bytes_per_pixel() == df.bytes_per_pixel()
            && src.samples() == 1
            && dst.samples() == 1
        {
            return self.copy_texture_blocks(op, (src, src_sub, b), (dst, dst_sub, origin));
        }
        dst.check_box(dst_sub.0, dst_sub.1, (origin, b.1))
            .map_err(|_| bad("copy box outside the destination subresource"))?;
        // a 2D (or 1D: 2D of height 1) slice into a 3D texture's depth slice and back:
        // Metal blits between textures of one kind, so through a staging buffer
        let is_3d = |t: &Texture| t.texture_type() == TextureType::D3;
        let same_kind = is_3d(src) == is_3d(dst);
        let is_lazy_raw = |t: &Texture| {
            !self.tbdr.lazy_depth.is_empty()
                && self
                    .tbdr
                    .lazy_depth
                    .is_lazy(t as *const Texture as usize as u64)
        };
        let (s_lazy, d_lazy) = (is_lazy_raw(src), is_lazy_raw(dst));
        // one subresource, overlapping boxes (D3D11 CopyWithOverlap): Metal blits need
        // disjoint regions, so through the staging buffer below
        let overlap = src.raw() == dst.raw() && src_sub == dst_sub && boxes_overlap(b, origin);
        if overlap && (src.samples() != 1 || sf.block_dim() != 1 || sf.has_stencil() || s_lazy) {
            return Err(ExecError::Unsupported {
                op,
                what: "overlapping copies within a multisampled, compressed or depth-stencil \
                       subresource",
            });
        }
        if sf == df && s_lazy == d_lazy && src.samples() == dst.samples() && same_kind && !overlap {
            self.note_break(crate::tbdr::BreakCause::CopyBlit);
            return self
                .command_buffer()
                .blit()
                .copy_texture(src, src_sub, b, dst, dst_sub, origin)
                .map_err(metal);
        }
        // Same-size formats (typeless families), and depth without stencil to or from
        // its colour twin (D32_FLOAT <-> R32_*, D16_UNORM <-> R16_*: D3D copies a depth
        // texture into an R32_TYPELESS staging texture to read it). Lazy depth-stencil
        // textures still belong to the D24S8/D32S8X24 family and never reinterpret with colour
        // or plain depth formats.
        let reinterpretable = sf.bytes_per_pixel() == df.bytes_per_pixel()
            && sf.block_dim() == df.block_dim()
            && !sf.has_stencil()
            && !df.has_stencil()
            && !s_lazy
            && !d_lazy
            && src.samples() == 1
            && dst.samples() == 1;
        if !reinterpretable {
            return Err(ExecError::Unsupported {
                op,
                what: "copies between incompatible formats",
            });
        }
        let row = b.1.0 as usize * sf.bytes_per_pixel();
        let pitches = (row, row * b.1.1 as usize);
        let len = src.image_len(b.1, pitches.0, pitches.1).map_err(metal)?;
        let staging = self.device.new_buffer(len).map_err(metal)?;
        self.note_break(crate::tbdr::BreakCause::CopyBlit);
        let e = self.command_buffer().blit();
        e.copy_box_to_buffer(src, src_sub.0, src_sub.1, b, &staging, 0, pitches)
            .map_err(metal)?;
        e.copy_buffer_to_box(
            &staging,
            0,
            pitches,
            dst,
            dst_sub.0,
            dst_sub.1,
            (origin, b.1),
        )
        .map_err(metal)
    }

    /// D3D's block-compressed <-> uncompressed copies (formats whose texel is as large as
    /// the other's block, e.g. BC1 and R32G32_UINT): one source block per destination texel
    /// or the other way round, through a staging buffer of the blocks' bytes.
    fn copy_texture_blocks(
        &mut self,
        op: u16,
        (src, src_sub, b): (&Texture, (u32, u32), TexBox),
        (dst, dst_sub, origin): (&Texture, (u32, u32), (u32, u32, u32)),
    ) -> Result<(), ExecError> {
        let metal = |msg| ExecError::Metal { op, msg };
        let (se, de) = (src.format().block_dim(), dst.format().block_dim());
        let bytes = src.format().bytes_per_pixel();
        // the box in blocks, clipped to the source subresource's block grid
        let (lw, lh, _) = src.level_extent(src_sub.0);
        let (x0, y0, z0) = b.0;
        let (w, h, d) = b.1;
        let bw = (x0 + w).min(lw).div_ceil(se) - x0 / se;
        let bh = (y0 + h).min(lh).div_ceil(se) - y0 / se;
        if bw == 0 || bh == 0 || d == 0 {
            return Ok(());
        }
        let src_box = (
            (x0, y0, z0),
            ((bw * se).min(lw - x0), (bh * se).min(lh - y0), d),
        );
        let (dw, dh, _) = dst.level_extent(dst_sub.0);
        let dst_size = (
            (bw * de).min(dw.saturating_sub(origin.0)),
            (bh * de).min(dh.saturating_sub(origin.1)),
            d,
        );
        if dst_size.0 == 0 || dst_size.1 == 0 {
            return Ok(());
        }
        let row = bw as usize * bytes;
        let pitches = (row, row * bh as usize);
        let staging = self
            .device
            .new_buffer(pitches.1 * d as usize)
            .map_err(metal)?;
        self.note_break(crate::tbdr::BreakCause::CopyBlit);
        let e = self.command_buffer().blit();
        e.copy_box_to_buffer(src, src_sub.0, src_sub.1, src_box, &staging, 0, pitches)
            .map_err(metal)?;
        e.copy_buffer_to_box(
            &staging,
            0,
            pitches,
            dst,
            dst_sub.0,
            dst_sub.1,
            (origin, dst_size),
        )
        .map_err(metal)
    }

    /// Reads box `b` of a depth + stencil texture's `sub` into `out` in D3D's `layout`
    /// (rows / images `pitches` apart): both aspects through staging buffers, then packed
    /// on the CPU (depth -> 24-bit UNORM for D24S8, see [`DsLayout`]).
    #[allow(
        clippy::too_many_arguments,
        reason = "the readback's subresource, box, output and pitches as the command decodes them"
    )]
    fn readback_depth_stencil(
        &mut self,
        op: u16,
        t: &Texture,
        layout: DsLayout,
        sub: (u32, u32),
        b: TexBox,
        out: &mut [u8],
        (row, image): (usize, usize),
    ) -> Result<(), ExecError> {
        let metal = |msg| ExecError::Metal { op, msg };
        let (w, h, d) = b.1;
        let (w, h, d) = (w as usize, h as usize, d as usize);
        let depth = self.device.new_buffer(w * h * d * 4).map_err(metal)?;
        let stencil = self.device.new_buffer(w * h * d).map_err(metal)?;
        self.note_break(crate::tbdr::BreakCause::Commit);
        let e = self.command_buffer().blit();
        e.copy_aspect_to_buffer(t, Aspect::Depth, sub, b, &depth, 0, (w * 4, w * h * 4))
            .map_err(metal)?;
        e.copy_aspect_to_buffer(t, Aspect::Stencil, sub, b, &stencil, 0, (w, w * h))
            .map_err(metal)?;
        self.sync(op, crate::SyncCause::Texture)?;
        let mut z = vec![0u8; w * h * d * 4];
        let mut s = vec![0u8; w * h * d];
        depth.read(0, &mut z).map_err(metal)?;
        stencil.read(0, &mut s).map_err(metal)?;
        let n = layout.bytes();
        for (i, (zs, &st)) in z.as_chunks::<4>().0.iter().zip(&s).enumerate() {
            let (x, y, k) = (i % w, i / w % h, i / (w * h));
            let at = k * image + y * row + x * n;
            layout.pack(f32::from_le_bytes(*zs), st, &mut out[at..at + n]);
        }
        Ok(())
    }

    /// Reads box `b` of an un-upgraded lazy `Depth32Float` depth-stencil texture into `out` in
    /// D3D's `layout`, packing the GPU depth with the subresource's tracked uniform `stencil_val`
    /// (no promotion to `Depth32FloatStencil8` required).
    #[allow(
        clippy::too_many_arguments,
        reason = "mirrors readback_depth_stencil plus the tracked uniform stencil byte"
    )]
    fn readback_lazy_depth_stencil(
        &mut self,
        op: u16,
        t: &Texture,
        layout: DsLayout,
        stencil_val: u8,
        (level, slice): (u32, u32),
        b: TexBox,
        out: &mut [u8],
        (row, image): (usize, usize),
    ) -> Result<(), ExecError> {
        let metal = |msg| ExecError::Metal { op, msg };
        let (w, h, d) = b.1;
        let (w, h, d) = (w as usize, h as usize, d as usize);
        let depth = self.device.new_buffer(w * h * d * 4).map_err(metal)?;
        self.note_break(crate::tbdr::BreakCause::Commit);
        self.command_buffer()
            .blit()
            .copy_box_to_buffer(t, level, slice, b, &depth, 0, (w * 4, w * h * 4))
            .map_err(metal)?;
        self.sync(op, crate::SyncCause::Texture)?;
        let mut z = vec![0u8; w * h * d * 4];
        depth.read(0, &mut z).map_err(metal)?;
        let n = layout.bytes();
        for (i, zs) in z.as_chunks::<4>().0.iter().enumerate() {
            let (x, y, k) = (i % w, i / w % h, i / (w * h));
            let at = k * image + y * row + x * n;
            layout.pack(f32::from_le_bytes(*zs), stencil_val, &mut out[at..at + n]);
        }
        self.stats.readbacks += 1;
        Ok(())
    }

    /// Prepares a whole-texture `CopyResource` between `src` and `dst` when either may be an
    /// un-upgraded lazy `Depth32Float` texture. Both-lazy copies stay `Depth32Float` and return
    /// `Some((src_pid, dst_pid))` for stencil clear propagation; mixed lazy/`D32S8` copies promote
    /// the lazy side first.
    #[allow(
        clippy::type_complexity,
        reason = "returns the (possibly upgraded) texture pair plus optional stencil-propagation ids"
    )]
    fn prepare_lazy_depth_copy_all(
        &mut self,
        op: u16,
        (_src_id, s): (u32, Arc<Texture>),
        (_dst_id, d): (u32, Arc<Texture>),
    ) -> Result<((Arc<Texture>, Arc<Texture>), Option<(u64, u64)>), ExecError> {
        if self.tbdr.lazy_depth.is_empty() {
            return Ok(((s, d), None));
        }
        let (spid, dpid) = (crate::tbdr::spec_id(&s), crate::tbdr::spec_id(&d));
        let (s_lazy, d_lazy) = (
            self.tbdr.lazy_depth.is_lazy(spid),
            self.tbdr.lazy_depth.is_lazy(dpid),
        );
        match (s_lazy, d_lazy) {
            (false, false) => Ok(((s, d), None)),
            (true, true) => Ok(((s, d), Some((spid, dpid)))),
            (true, false) if d.format().has_stencil() => {
                let s = self.upgrade_depth_stencil_arc(
                    op,
                    s,
                    vmmate_gpucmd::lazydepth::UpgradeReason::Copy,
                    false,
                )?;
                Ok(((s, d), None))
            }
            (false, true) if s.format().has_stencil() => {
                let d = self.upgrade_depth_stencil_arc(
                    op,
                    d,
                    vmmate_gpucmd::lazydepth::UpgradeReason::Copy,
                    false,
                )?;
                Ok(((s, d), None))
            }
            _ => Ok(((s, d), None)),
        }
    }

    /// Prepares a `CopySubresourceRegion` between `src` and `dst` when either may be an
    /// un-upgraded lazy `Depth32Float` texture. Whole-subresource or equal-stencil both-lazy
    /// copies stay `Depth32Float`; partial-box copies with differing stencil values or mixed
    /// lazy/`D32S8` copies promote the lazy side(s) first.
    #[allow(
        clippy::type_complexity,
        reason = "returns the (possibly upgraded) texture pair plus optional stencil-propagation ids"
    )]
    fn prepare_lazy_depth_copy_sub(
        &mut self,
        op: u16,
        (_src_id, s, s_sub, b): (u32, Arc<Texture>, (u32, u32), TexBox),
        (_dst_id, d, d_sub, dst_origin): (u32, Arc<Texture>, (u32, u32), (u32, u32, u32)),
    ) -> Result<((Arc<Texture>, Arc<Texture>), Option<(u64, u64)>), ExecError> {
        if self.tbdr.lazy_depth.is_empty() {
            return Ok(((s, d), None));
        }
        let (spid, dpid) = (crate::tbdr::spec_id(&s), crate::tbdr::spec_id(&d));
        let (s_lazy, d_lazy) = (
            self.tbdr.lazy_depth.is_lazy(spid),
            self.tbdr.lazy_depth.is_lazy(dpid),
        );
        match (s_lazy, d_lazy) {
            (false, false) => Ok(((s, d), None)),
            (true, true) => {
                let whole = b == ((0, 0, 0), s.level_extent(s_sub.0))
                    && dst_origin == (0, 0, 0)
                    && b.1 == d.level_extent(d_sub.0);
                let s_st = self.tbdr.lazy_depth.stencil_for(spid, s_sub.0, s_sub.1);
                let d_st = self.tbdr.lazy_depth.stencil_for(dpid, d_sub.0, d_sub.1);
                if whole || s_st == d_st {
                    return Ok(((s, d), whole.then_some((spid, dpid))));
                }
                let same = Arc::ptr_eq(&s, &d);
                let s = self.upgrade_depth_stencil_arc(
                    op,
                    s,
                    vmmate_gpucmd::lazydepth::UpgradeReason::Copy,
                    false,
                )?;
                let d = if same {
                    s.clone()
                } else {
                    self.upgrade_depth_stencil_arc(
                        op,
                        d,
                        vmmate_gpucmd::lazydepth::UpgradeReason::Copy,
                        false,
                    )?
                };
                Ok(((s, d), None))
            }
            (true, false) if d.format().has_stencil() => {
                let s = self.upgrade_depth_stencil_arc(
                    op,
                    s,
                    vmmate_gpucmd::lazydepth::UpgradeReason::Copy,
                    false,
                )?;
                Ok(((s, d), None))
            }
            (false, true) if s.format().has_stencil() => {
                let d = self.upgrade_depth_stencil_arc(
                    op,
                    d,
                    vmmate_gpucmd::lazydepth::UpgradeReason::Copy,
                    false,
                )?;
                Ok(((s, d), None))
            }
            _ => Ok(((s, d), None)),
        }
    }

    /// Where a texture readback reads and how it lays the bytes out: (level, slice, box,
    /// row pitch, image pitch, bytes needed).
    fn readback_geometry(
        &self,
        op: u16,
        t: &Texture,
        (resource, subresource, src_box): (u32, u32, Option<Box3>),
        (row_pitch, depth_pitch): (u32, u32),
    ) -> Result<(u32, u32, TexBox, usize, usize, usize), ExecError> {
        let bad = |what| ExecError::BadValue { op, what };
        let dxgi = match self.objects.get(&resource) {
            Some(Object::Texture(_, f)) => *f,
            _ => 0,
        };
        let (level, slice) = subresource_of(op, t, subresource)?;
        let b = t.fit_box(level, tex_box(op, t, level, src_box)?);
        t.check_box(level, slice, b)
            .map_err(|_| bad("readback box outside the subresource"))?;
        let bpp = crate::formats::d3d_bytes_per_pixel(dxgi, t.format());
        let dim = t.format().block_dim();
        let row = match row_pitch {
            0 => b.1.0.div_ceil(dim) as usize * bpp,
            p => p as usize,
        };
        let image = match depth_pitch {
            0 => row * t.format().rows(b.1.1),
            p => p as usize,
        };
        let need = image_len_blocks(bpp, dim, b.1, row, image)
            .map_err(|msg| ExecError::Metal { op, msg })?;
        Ok((level, slice, b, row, image, need))
    }

    /// `CopyBufferToTexture` (1.16): box `dst_box` of texture `dst`'s subresource from the
    /// rows of buffer `src` starting at `offset`, as a blit in queue order (the GPU reads
    /// the buffer when the copy runs: producer memory is not copied on the CPU). Depth +
    /// stencil textures take their CPU path (`update_texture` unpacks the D3D layout) from
    /// the buffer's CPU-visible contents.
    fn copy_buffer_to_texture(
        &mut self,
        op: u16,
        (dst, dst_subresource, dst_box): (u32, u32, Box3),
        (src, offset): (u32, u64),
        pitches: (u32, u32),
    ) -> Result<(), ExecError> {
        let bad = |what| ExecError::BadValue { op, what };
        let metal = |msg| ExecError::Metal { op, msg };
        let (mut t, dxgi) = self.texture(op, dst)?;
        let b = match self.res(op, src)? {
            Res::Buf(b) => b,
            Res::Tex(_) => {
                return Err(ExecError::WrongKind {
                    op,
                    id: src,
                    expected: "buffer",
                });
            }
        };
        if t.samples() > 1 {
            return Err(ExecError::Unsupported {
                op,
                what: "copies into multisampled textures",
            });
        }
        let (level, slice, bx, row, image, need) =
            self.readback_geometry(op, &t, (dst, dst_subresource, Some(dst_box)), pitches)?;
        let start = usize::try_from(offset).map_err(|_| bad("buffer offset"))?;
        if start.checked_add(need).is_none_or(|end| end as u64 > b.len) {
            return Err(bad("buffer range shorter than the box"));
        }
        if !self.tbdr.lazy_depth.is_empty()
            && self.tbdr.lazy_depth.is_lazy(crate::tbdr::spec_id(&t))
        {
            t = self.upgrade_depth_stencil_arc(
                op,
                t,
                vmmate_gpucmd::lazydepth::UpgradeReason::Upload,
                false,
            )?;
        }
        if t.format().has_stencil() {
            self.cpu_current(op, &b, crate::SyncCause::Texture)?;
            let mut bytes = vec![0u8; need];
            b.buffer.read(start, &mut bytes).map_err(metal)?;
            return self.update_texture(op, &t, dxgi, (level, slice), bx, &bytes, (row, image));
        }
        self.batch.touch(&t);
        self.note_break(crate::tbdr::BreakCause::CopyBlit);
        self.command_buffer_tracked()
            .blit()
            .copy_buffer_to_box(&b.buffer, start, (row, image), &t, level, slice, bx)
            .map_err(metal)?;
        self.stats.buffer_texture_copies += 1;
        Ok(())
    }

    /// `ReadbackMemory` (1.5): as `Readback`, into producer memory at `addr`, without
    /// waiting for the GPU where it can (see the module docs).
    fn readback_memory(
        &mut self,
        op: u16,
        (resource, subresource, src_box): (u32, u32, Option<Box3>),
        (addr, len): (u64, u64),
        pitches: (u32, u32),
    ) -> Result<(), ExecError> {
        let bad = |what| ExecError::BadValue { op, what };
        let metal = |msg| ExecError::Metal { op, msg };
        let size = usize::try_from(len).map_err(|_| bad("readback memory size"))?;
        let res = self.res(op, resource)?;
        // SAFETY: protocol contract (`Ext::ReadbackMemory`): `addr..addr + len` is producer
        // memory of this process, page-aligned (decoder), which the producer keeps and
        // leaves untouched until the next Fence completes (after every write below).
        let wrap = |device: &vmmate_metal::Device| unsafe {
            device.new_buffer_no_copy(addr as *mut u8, size)
        };
        match res {
            Res::Buf(b) => {
                if subresource != 0 {
                    return Err(bad("buffer subresource"));
                }
                let (first, end) = match src_box {
                    Some(x) => (u64::from(x.left), u64::from(x.right)),
                    None => (0, b.len),
                };
                if first >= end || end > b.len || end - first > len {
                    return Err(bad("buffer readback range"));
                }
                let n = (end - first) as usize;
                self.retire();
                if b.last_gpu_write_for_read() > self.completed {
                    // GPU writes pending: an ordered copy, no wait.
                    let dst = wrap(&self.device).map_err(metal)?;
                    self.note_break(crate::tbdr::BreakCause::Commit);
                    self.command_buffer()
                        .blit()
                        .copy_buffer(&b.buffer, first as usize, &dst, 0, n)
                        .map_err(metal)?;
                } else {
                    // SAFETY: as `wrap` (`n <= len` checked above).
                    let out = unsafe { std::slice::from_raw_parts_mut(addr as *mut u8, n) };
                    b.buffer.read(first as usize, out).map_err(metal)?;
                }
            }
            Res::Tex(t) => {
                self.skip.mark_readback(&*t);
                let (level, slice, b, row, image, need) =
                    self.readback_geometry(op, &t, (resource, subresource, src_box), pitches)?;
                if need > size {
                    return Err(bad("readback range shorter than the box"));
                }
                if t.samples() > 1 {
                    return Err(ExecError::Unsupported {
                        op,
                        what: "readback of multisampled textures",
                    });
                }
                if t.format().has_stencil() {
                    let dxgi = match self.objects.get(&resource) {
                        Some(Object::Texture(_, f)) => *f,
                        _ => 0,
                    };
                    let layout = DsLayout::of(dxgi)
                        .ok_or(ExecError::UnsupportedFormat { op, format: dxgi })?;
                    // SAFETY: as `wrap` (`need <= len` checked above).
                    let out = unsafe { std::slice::from_raw_parts_mut(addr as *mut u8, need) };
                    return self.readback_depth_stencil(
                        op,
                        &t,
                        layout,
                        (level, slice),
                        b,
                        out,
                        (row, image),
                    );
                }
                if !self.tbdr.lazy_depth.is_empty()
                    && let Some(stencil_val) =
                        self.tbdr
                            .lazy_depth
                            .stencil_for(crate::tbdr::spec_id(&t), level, slice)
                {
                    let dxgi = match self.objects.get(&resource) {
                        Some(Object::Texture(_, f)) => *f,
                        _ => 0,
                    };
                    let layout = DsLayout::of(dxgi)
                        .ok_or(ExecError::UnsupportedFormat { op, format: dxgi })?;
                    // SAFETY: as `wrap` (`need <= len` checked above).
                    let out = unsafe { std::slice::from_raw_parts_mut(addr as *mut u8, need) };
                    return self.readback_lazy_depth_stencil(
                        op,
                        &t,
                        layout,
                        stencil_val,
                        (level, slice),
                        b,
                        out,
                        (row, image),
                    );
                }
                let dst = wrap(&self.device).map_err(metal)?;
                self.note_break(crate::tbdr::BreakCause::Commit);
                self.command_buffer()
                    .blit()
                    .copy_box_to_buffer(&t, level, slice, b, &dst, 0, (row, image))
                    .map_err(metal)?;
            }
        }
        self.stats.readbacks += 1;
        self.stats.async_readbacks += 1;
        Ok(())
    }

    /// `Readback`: `src_box` of `resource`'s `subresource` into heap bytes
    /// `offset..offset + len` (rows / images `pitches` apart; 0 = tightly packed).
    fn readback(
        &mut self,
        op: u16,
        (resource, subresource, src_box): (u32, u32, Option<Box3>),
        heap: &mut Heap<'_>,
        (offset, len): (u64, u64),
        (row_pitch, depth_pitch): (u32, u32),
    ) -> Result<(), ExecError> {
        let bad = |what| ExecError::BadValue { op, what };
        let metal = |msg| ExecError::Metal { op, msg };
        let res = self.res(op, resource)?;
        let Some(mut bytes) = heap.bytes_mut() else {
            return Err(ExecError::Unsupported {
                op,
                what: "readback into a read-only upload heap",
            });
        };
        let start = usize::try_from(offset).map_err(|_| bad("readback range"))?;
        let n = usize::try_from(len).map_err(|_| bad("readback range"))?;
        let out = start
            .checked_add(n)
            .and_then(|end| bytes.get_mut(start..end))
            .ok_or(bad("readback range outside the upload heap"))?;
        match res {
            Res::Buf(b) => {
                if subresource != 0 {
                    return Err(bad("buffer subresource"));
                }
                let (first, end) = match src_box {
                    Some(x) => (u64::from(x.left), u64::from(x.right)),
                    None => (0, b.len),
                };
                if first >= end || end > b.len || end - first > len {
                    return Err(bad("buffer readback range"));
                }
                // CPU contents are current unless GPU writes (UAVs) are pending.
                self.cpu_current(op, &b, crate::SyncCause::Readback)?;
                let out = &mut out[..(end - first) as usize];
                b.buffer.read(first as usize, out).map_err(metal)?;
            }
            Res::Tex(t) => {
                self.skip.mark_readback(&*t);
                let dxgi = match self.objects.get(&resource) {
                    Some(Object::Texture(_, f)) => *f,
                    _ => 0,
                };
                let (level, slice) = subresource_of(op, &t, subresource)?;
                let b = t.fit_box(level, tex_box(op, &t, level, src_box)?);
                t.check_box(level, slice, b)
                    .map_err(|_| bad("readback box outside the subresource"))?;
                let bpp = crate::formats::d3d_bytes_per_pixel(dxgi, t.format());
                let dim = t.format().block_dim();
                let row = match row_pitch {
                    0 => b.1.0.div_ceil(dim) as usize * bpp,
                    p => p as usize,
                };
                let image = match depth_pitch {
                    0 => row * t.format().rows(b.1.1),
                    p => p as usize,
                };
                let need = image_len_blocks(bpp, dim, b.1, row, image).map_err(metal)?;
                let out = out
                    .get_mut(..need)
                    .ok_or(bad("readback range shorter than the box"))?;
                if t.samples() > 1 {
                    return Err(ExecError::Unsupported {
                        op,
                        what: "readback of multisampled textures",
                    });
                }
                if t.format().has_stencil() {
                    let layout = DsLayout::of(dxgi)
                        .ok_or(ExecError::UnsupportedFormat { op, format: dxgi })?;
                    return self.readback_depth_stencil(
                        op,
                        &t,
                        layout,
                        (level, slice),
                        b,
                        out,
                        (row, image),
                    );
                }
                if !self.tbdr.lazy_depth.is_empty()
                    && let Some(stencil_val) =
                        self.tbdr
                            .lazy_depth
                            .stencil_for(crate::tbdr::spec_id(&t), level, slice)
                {
                    let layout = DsLayout::of(dxgi)
                        .ok_or(ExecError::UnsupportedFormat { op, format: dxgi })?;
                    return self.readback_lazy_depth_stencil(
                        op,
                        &t,
                        layout,
                        stencil_val,
                        (level, slice),
                        b,
                        out,
                        (row, image),
                    );
                }
                if t.storage() == StorageMode::Shared {
                    self.sync(op, crate::SyncCause::Texture)?;
                    t.read_box(level, slice, b, out, row, image)
                        .map_err(metal)?;
                } else {
                    // GPU-only (depth): through a staging buffer.
                    let staging = self.device.new_buffer(need).map_err(metal)?;
                    self.note_break(crate::tbdr::BreakCause::Commit);
                    self.command_buffer()
                        .blit()
                        .copy_box_to_buffer(&t, level, slice, b, &staging, 0, (row, image))
                        .map_err(metal)?;
                    self.sync(op, crate::SyncCause::Texture)?;
                    staging.read(0, out).map_err(metal)?;
                }
            }
        }
        self.stats.readbacks += 1;
        Ok(())
    }
}

/// Whether `surface` can back a `width` x `height` NV12 (103) or P010 (104) texture
/// (`Ext::ImportSurface`): two planes whose elements are the format's (an NV12 surface
/// imported as P010 would make 2-byte texels over 1-byte rows), and both planes' textures
/// (luma `width` x `height`, chroma half that) inside the surface's memory
/// ([`IoSurface::plane_fits`]: bounded by bytes per row and the allocation, not by the
/// planes' reported size, so a decoder's visible-size frame takes its coded-size texture).
/// The executor checks it at import; the bridge (`vmm_gpu_surface_check`) lets the caller
/// check it first, synchronously.
pub fn surface_import_check(
    surface: &vmmate_metal::IoSurface,
    format: u32,
    width: u32,
    height: u32,
) -> Result<(), ImportRefusal> {
    use ImportRefusal::*;
    let fourcc = |c: &[u8; 4]| u32::from_be_bytes(*c);
    // the surface's own pixel format: biplanar 4:2:0 of the format's depth, uncompressed
    // and untiled (a compressed or tiled surface's planes are not rows at the plane's
    // stride; a 4:2:2 or 4:4:4 one decodes with wrong colours)
    let (bpe, fourccs): ([usize; 2], [u32; 2]) = match format {
        103 => ([1, 2], [fourcc(b"420v"), fourcc(b"420f")]),
        104 => ([2, 4], [fourcc(b"x420"), fourcc(b"xf20")]),
        _ => return Err(Format),
    };
    if width == 0 || height == 0 || !width.is_multiple_of(2) || !height.is_multiple_of(2) {
        return Err(Size);
    }
    if surface.plane_count() != 2 || !fourccs.contains(&surface.pixel_format()) {
        return Err(PixelFormat);
    }
    for (plane, want) in bpe.into_iter().enumerate() {
        let (pw, ph) = if plane == 0 {
            (width, height)
        } else {
            (width / 2, height / 2)
        };
        if surface.plane_layout(plane).0 != want {
            return Err(Layout);
        }
        if !surface.plane_fits(plane, pw, ph, want) {
            return Err(PastMemory);
        }
    }
    Ok(())
}

/// Why [`surface_import_check`] refused a surface.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImportRefusal {
    /// Not NV12 (103) or P010 (104).
    Format,
    /// Empty or odd.
    Size,
    /// Not a biplanar surface of a pixel format the DXGI format takes.
    PixelFormat,
    /// Planes' element sizes not the format's.
    Layout,
    /// A plane's texture would extend past its plane's memory.
    PastMemory,
}

impl ImportRefusal {
    pub fn what(self) -> &'static str {
        match self {
            ImportRefusal::Format => "import format",
            ImportRefusal::Size => "import size",
            ImportRefusal::PixelFormat => "IOSurface is not a biplanar surface of the format",
            ImportRefusal::Layout => "IOSurface plane layout does not match the format",
            ImportRefusal::PastMemory => "texture larger than the IOSurface's memory",
        }
    }
}

impl Executor {
    /// Ext::ImportSurface (1.9): the two plane textures of an NV12 / P010 texture over planes
    /// 0 and 1 of this process's IOSurface `surface`, without a copy (decoded video frames;
    /// docs/designs/d3d11-planar-video.md). Pixel-format views are allowed from the start
    /// (UINT views of the planes): upgrading would copy the planes off the surface.
    fn import_surface(
        &mut self,
        op: u16,
        ids: [u32; 2],
        format: u32,
        (w, h): (u32, u32),
        surface: u32,
    ) -> Result<(), ExecError> {
        use vmmate_metal::{IoSurface, PixelFormat, SurfaceUse, TextureUsage};
        let bad = |what| ExecError::BadValue { op, what };
        // The producer took one use of the surface for this import (Ext::ImportSurface):
        // adopted first, so every way out gives it back (a refused import at once, a made
        // one once its textures are gone and the GPU is done with them).
        let used = SurfaceUse::adopt(IoSurface::lookup(surface).ok_or(bad("no such IOSurface"))?);
        let s = used.surface();
        self.fresh(op, ids[0])?;
        self.fresh(op, ids[1])?;
        let planes = match format {
            103 => [(PixelFormat::R8Unorm, 61), (PixelFormat::Rg8Unorm, 49)],
            104 => [(PixelFormat::R16Unorm, 56), (PixelFormat::Rg16Unorm, 35)],
            _ => return Err(bad("import format")),
        };
        surface_import_check(s, format, w, h).map_err(|r| bad(r.what()))?;
        let usage = TextureUsage::SHADER_READ
            | TextureUsage::RENDER_TARGET
            | TextureUsage::PIXEL_FORMAT_VIEW;
        let mut made = Vec::with_capacity(2);
        for (plane, (pf, dxgi)) in planes.into_iter().enumerate() {
            let size = if plane == 0 { (w, h) } else { (w / 2, h / 2) };
            let t = self
                .device
                .new_texture_iosurface_plane(s, plane, pf, size, usage)
                .map_err(|msg| ExecError::Metal { op, msg })?;
            made.push((ids[plane], Object::Texture(std::sync::Arc::new(t), dxgi)));
        }
        // the adopted use, held while either plane texture may be read (`surface_uses`)
        let used = std::sync::Arc::new(used);
        for (id, o) in made {
            if let Object::Texture(ref tex, _) = o {
                self.tbdr.clear_elide_pin(tex);
            }
            self.objects.insert(id, o);
            self.surface_uses.insert(id, used.clone());
            self.n12_texture(id);
        }
        Ok(())
    }
}

/// Whether bytes [a, a + n) and [b, b + n) of one buffer overlap (n > 0).
fn ranges_overlap(a: u64, b: u64, n: u64) -> bool {
    a < b.saturating_add(n) && b < a.saturating_add(n)
}

/// Whether box `b` of a subresource and the box of the same size at `origin` overlap.
fn boxes_overlap(b: TexBox, origin: (u32, u32, u32)) -> bool {
    let ((x, y, z), (w, h, d)) = b;
    let axis = |a: u32, o: u32, n: u32| {
        n > 0
            && u64::from(a) < u64::from(o) + u64::from(n)
            && u64::from(o) < u64::from(a) + u64::from(n)
    };
    axis(x, origin.0, w) && axis(y, origin.1, h) && axis(z, origin.2, d)
}

#[cfg(test)]
mod overlap_tests {
    use super::{boxes_overlap, ranges_overlap};

    #[test]
    fn overlapping_copy_regions_are_detected() {
        assert!(ranges_overlap(0, 8, 16));
        assert!(ranges_overlap(8, 0, 16));
        assert!(!ranges_overlap(0, 16, 16));
        assert!(!ranges_overlap(16, 0, 16));
        assert!(ranges_overlap(u64::MAX - 4, u64::MAX - 8, 8));
        let b = ((4, 4, 0), (8, 8, 1));
        assert!(boxes_overlap(b, (10, 10, 0)));
        assert!(!boxes_overlap(b, (12, 4, 0)));
        assert!(!boxes_overlap(b, (4, 12, 0)));
        assert!(!boxes_overlap(b, (4, 4, 1)));
        assert!(!boxes_overlap(((0, 0, 0), (0, 4, 1)), (0, 0, 0)));
        assert!(boxes_overlap(
            ((0, 0, 0), (u32::MAX, 1, 1)),
            (u32::MAX - 1, 0, 0)
        ));
    }
}

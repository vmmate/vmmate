//! Render encoder interface used by the draw, binding, mesh and stream-output paths.

use crate::pipeline::Pipeline;
use std::sync::Arc;
use vmmate_metal::{
    Buffer, DepthStencilState, IndexType, Primitive, RenderEncoder, Sampler, Texture,
};

/// Where the draw path sends encoder state: a live render encoder.
pub(crate) trait Enc {
    fn set_pipeline(&mut self, p: &Arc<Pipeline>);
    fn set_depth_stencil_state(&mut self, s: &Arc<DepthStencilState>);
    fn set_stencil_reference(&mut self, v: u32);
    fn set_blend_color(&mut self, c: [f32; 4]);
    /// A vertex-stage buffer; `stride` with dynamic strides.
    fn set_vertex_buffer(&mut self, slot: u32, b: &Buffer, offset: usize, stride: Option<u32>);
    fn set_fragment_buffer(&mut self, slot: u32, b: &Buffer, offset: usize);
    fn set_bytes(&mut self, vertex: bool, slot: u32, data: &[u8]);
    fn set_texture(&mut self, vertex: bool, slot: u32, t: &Arc<Texture>);
    fn set_sampler(&mut self, vertex: bool, slot: u32, s: &Arc<Sampler>);
    fn set_viewport(&mut self, v: [f32; 6]);
    fn set_scissor(&mut self, r: (u32, u32, u32, u32));
    /// Several viewports and their scissors (`[[viewport_array_index]]`, VMMATE_D3D12_RASTER).
    fn set_viewports(&mut self, v: &[[f32; 6]], r: &[(u32, u32, u32, u32)]);
    /// D3D12 OMSetDepthBounds (a valid range, checked by the decoder).
    fn set_depth_bounds(&mut self, min: f32, max: f32);
    fn set_raster(&mut self, r: &crate::formats::Raster);
    fn draw(&mut self, p: Primitive, start: u32, count: u32, instances: u32, base_instance: u32);
    fn draw_indexed(&mut self, d: Indexed<'_>);
    /// Mesh pipelines (geometry shaders): the object and mesh stages' tables.
    fn set_mesh_stage_buffer(&mut self, s: MeshStage, slot: u32, b: &Buffer, offset: usize);
    fn set_mesh_stage_bytes(&mut self, s: MeshStage, slot: u32, data: &[u8]);
    fn set_mesh_stage_texture(&mut self, s: MeshStage, slot: u32, t: &Arc<Texture>);
    fn set_mesh_stage_sampler(&mut self, s: MeshStage, slot: u32, sm: &Arc<Sampler>);
    /// Resources the draws reach only through descriptor heap records (`dheap`): raw
    /// MTLResource ids kept alive by the heaps (or their graveyard) until the command
    /// buffer completes; `stages`: MTLRenderStages bits.
    fn use_resources(&mut self, ids: &[vmmate_metal::Id], write: bool, stages: usize);
    /// Textures the draws reach without a hazard-tracked binding of their own: read
    /// through texture records (`bind.rs`, `VMMATE_GPU_RECORDS`), or written by a
    /// fragment function as UAVs (`write`: Metal does not order those writes before a
    /// later blit otherwise). Declared for `stages` (MTLRenderStages bits): resident,
    /// hazard-tracked, and retained by the (retained-reference) command buffer.
    fn use_textures(&mut self, ts: &[Arc<Texture>], write: bool, stages: usize);
    fn draw_mesh_threadgroups(&mut self, groups: u32, object_threads: u32, mesh_threads: u32);
    /// A D3D12 mesh draw (`mesh12`): a 3-D grid of threadgroups, or (`indirect`) the grid
    /// the GPU reads from MTLDispatchThreadgroupsIndirectArguments at that buffer and offset;
    /// threads per object and per mesh threadgroup.
    fn draw_mesh_grid(&mut self, grid: MeshGrid<'_>, object: [u32; 3], mesh: [u32; 3]);
    /// A tessellated draw: the factor buffer, then `patches` patches (`tess.rs`).
    fn draw_patches(&mut self, factors: &Buffer, offset: usize, control_points: u32, patches: u32);
    /// An indexed draw whose arguments the GPU wrote (`tess.rs` isolines): uint32 indices
    /// from `indices`, MTLDrawIndexedPrimitivesIndirectArguments from `args`.
    fn draw_indexed_indirect(
        &mut self,
        p: Primitive,
        indices: (&Buffer, usize),
        args: (&Buffer, usize),
    );
    /// A D3D11 indirect draw (protocol 1.24, `exec/indirect.rs`): MTLDrawPrimitivesIndirect-
    /// or MTLDrawIndexedPrimitivesIndirectArguments at `args` (validated on the GPU first);
    /// `indices`: the index type, buffer and byte offset of an indexed draw.
    fn draw_indirect(
        &mut self,
        p: Primitive,
        args: (&Buffer, usize),
        indices: Option<(IndexType, &Buffer, usize)>,
    );
}

/// The grid of a D3D12 mesh draw ([`Enc::draw_mesh_grid`]).
#[derive(Clone, Copy)]
pub(crate) enum MeshGrid<'a> {
    Direct([u32; 3]),
    Indirect(&'a Buffer, usize),
}

/// The stages of a mesh or tessellation pipeline.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MeshStage {
    Object,
    Mesh,
    /// The render vertex stage (a tessellated draw's domain shader).
    Vertex,
}

/// DrawIndexedInstanced arguments.
pub(crate) struct Indexed<'a> {
    pub prim: Primitive,
    pub count: u32,
    pub ty: IndexType,
    pub buffer: &'a Buffer,
    pub offset: usize,
    pub instances: u32,
    pub base_vertex: i32,
    pub base_instance: u32,
}

impl Enc for RenderEncoder {
    fn set_pipeline(&mut self, p: &Arc<Pipeline>) {
        RenderEncoder::set_pipeline(self, &p.state);
        self.tag(p.shaders.0, p.shaders.1);
    }
    fn set_depth_stencil_state(&mut self, s: &Arc<DepthStencilState>) {
        RenderEncoder::set_depth_stencil_state(self, s);
    }
    fn set_stencil_reference(&mut self, v: u32) {
        RenderEncoder::set_stencil_reference(self, v);
    }
    fn set_blend_color(&mut self, c: [f32; 4]) {
        RenderEncoder::set_blend_color(self, c);
    }
    fn set_vertex_buffer(&mut self, slot: u32, b: &Buffer, offset: usize, stride: Option<u32>) {
        match stride {
            Some(s) => self.set_vertex_buffer_with_stride(slot, b, offset, s),
            None => RenderEncoder::set_vertex_buffer(self, slot, b, offset),
        }
    }
    fn set_fragment_buffer(&mut self, slot: u32, b: &Buffer, offset: usize) {
        RenderEncoder::set_fragment_buffer(self, slot, b, offset);
    }
    fn set_bytes(&mut self, vertex: bool, slot: u32, data: &[u8]) {
        if vertex {
            self.set_vertex_bytes(slot, data);
        } else {
            self.set_fragment_bytes(slot, data);
        }
    }
    fn set_texture(&mut self, vertex: bool, slot: u32, t: &Arc<Texture>) {
        if vertex {
            self.set_vertex_texture(slot, t);
        } else {
            self.set_fragment_texture(slot, t);
        }
    }
    fn set_sampler(&mut self, vertex: bool, slot: u32, s: &Arc<Sampler>) {
        if vertex {
            self.set_vertex_sampler(slot, s);
        } else {
            self.set_fragment_sampler(slot, s);
        }
    }
    fn set_viewport(&mut self, [x, y, w, h, n, f]: [f32; 6]) {
        RenderEncoder::set_viewport(self, x, y, w, h, n, f);
    }
    fn set_scissor(&mut self, (x, y, w, h): (u32, u32, u32, u32)) {
        RenderEncoder::set_scissor(self, x, y, w, h);
    }
    fn set_viewports(&mut self, v: &[[f32; 6]], r: &[(u32, u32, u32, u32)]) {
        RenderEncoder::set_viewports(self, v);
        RenderEncoder::set_scissors(self, r);
    }
    fn set_depth_bounds(&mut self, min: f32, max: f32) {
        // (the hello offers DEPTH_BOUNDS only where the self-test found the selector)
        static SAID: std::sync::Once = std::sync::Once::new();
        if !RenderEncoder::set_depth_test_bounds(self, min, max) {
            SAID.call_once(|| {
                eprintln!("vmmate-gpu: depth bounds ({min}, {max}) not set: the encoder refused")
            });
        }
    }
    fn set_raster(&mut self, r: &crate::formats::Raster) {
        self.set_cull_mode(r.cull);
        self.set_front_facing_winding(r.winding);
        self.set_triangle_fill_mode(r.fill);
        self.set_depth_clip_mode(r.clip);
        self.set_depth_bias(r.bias[0], r.bias[1], r.bias[2]);
    }
    fn draw(&mut self, p: Primitive, start: u32, count: u32, instances: u32, base_instance: u32) {
        RenderEncoder::draw(self, p, start, count, instances, base_instance);
    }
    fn set_mesh_stage_buffer(&mut self, s: MeshStage, slot: u32, b: &Buffer, offset: usize) {
        match s {
            MeshStage::Object => self.set_object_buffer(slot, b, offset),
            MeshStage::Mesh => self.set_mesh_buffer(slot, b, offset),
            MeshStage::Vertex => self.set_vertex_buffer(slot, b, offset),
        }
    }
    fn set_mesh_stage_bytes(&mut self, s: MeshStage, slot: u32, data: &[u8]) {
        match s {
            MeshStage::Object => self.set_object_bytes(slot, data),
            MeshStage::Mesh => self.set_mesh_bytes(slot, data),
            MeshStage::Vertex => self.set_vertex_bytes(slot, data),
        }
    }
    fn set_mesh_stage_texture(&mut self, s: MeshStage, slot: u32, t: &Arc<Texture>) {
        match s {
            MeshStage::Object => self.set_object_texture(slot, t),
            MeshStage::Mesh => self.set_mesh_texture(slot, t),
            MeshStage::Vertex => self.set_vertex_texture(slot, t),
        }
    }
    fn set_mesh_stage_sampler(&mut self, s: MeshStage, slot: u32, sm: &Arc<Sampler>) {
        match s {
            MeshStage::Object => self.set_object_sampler(slot, sm),
            MeshStage::Mesh => self.set_mesh_sampler(slot, sm),
            MeshStage::Vertex => self.set_vertex_sampler(slot, sm),
        }
    }
    fn draw_mesh_threadgroups(&mut self, groups: u32, object_threads: u32, mesh_threads: u32) {
        RenderEncoder::draw_mesh_threadgroups(self, groups, object_threads, mesh_threads);
    }
    fn draw_mesh_grid(&mut self, grid: MeshGrid<'_>, object: [u32; 3], mesh: [u32; 3]) {
        match grid {
            MeshGrid::Direct(g) => self.draw_mesh_threadgroups_3d(g, object, mesh),
            MeshGrid::Indirect(b, off) => {
                self.draw_mesh_threadgroups_indirect(b, off, object, mesh)
            }
        }
    }
    fn draw_patches(&mut self, factors: &Buffer, offset: usize, control_points: u32, patches: u32) {
        self.set_tessellation_factor_buffer(factors, offset);
        RenderEncoder::draw_patches(self, control_points, 0, patches);
    }
    fn draw_indexed_indirect(
        &mut self,
        p: Primitive,
        indices: (&Buffer, usize),
        args: (&Buffer, usize),
    ) {
        RenderEncoder::draw_indexed_indirect(
            self,
            p,
            IndexType::U32,
            indices.0,
            indices.1,
            args.0,
            args.1,
        );
    }
    fn draw_indirect(
        &mut self,
        p: Primitive,
        args: (&Buffer, usize),
        indices: Option<(IndexType, &Buffer, usize)>,
    ) {
        match indices {
            Some((ty, b, off)) => {
                RenderEncoder::draw_indexed_indirect(self, p, ty, b, off, args.0, args.1)
            }
            None => RenderEncoder::draw_indirect(self, p, args.0, args.1),
        }
    }
    fn use_resources(&mut self, ids: &[vmmate_metal::Id], write: bool, stages: usize) {
        RenderEncoder::use_resources(self, ids, write, stages);
    }
    fn use_textures(&mut self, ts: &[Arc<Texture>], write: bool, stages: usize) {
        // at most a record's worth (128) per call; no allocation for the usual few
        let mut raw = [std::ptr::null_mut(); 32];
        for chunk in ts.chunks(raw.len()) {
            for (r, t) in raw.iter_mut().zip(chunk) {
                *r = t.raw();
            }
            RenderEncoder::use_resources(self, &raw[..chunk.len()], write, stages);
        }
    }
    fn draw_indexed(&mut self, d: Indexed<'_>) {
        RenderEncoder::draw_indexed(
            self,
            d.prim,
            d.count,
            d.ty,
            d.buffer,
            d.offset,
            d.instances,
            d.base_vertex,
            d.base_instance,
        );
    }
}

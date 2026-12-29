//! The dry run behind a `ListClosed` with `list_flags::CHECK`:
//! the list encoder runs against an encoder that
//! makes no Metal call and data pages that hold nothing, so every refusal the encoder can raise
//! from the records and Reg12 (a fallback cause, a missing id, a malformed record) is found
//! before the producer sends the list natively. Metal-side refusals cannot be found this way.

use std::marker::PhantomData;

use super::enc::{
    Attachment, Backend12, BufImage, Enc12, IndexType, PassDesc, Prim, Raster, Scissor, Stages,
    StoreAction, Sub, Viewport, VisMode, Visibility,
};
use super::root::DataPages;

/// An `Enc12` that encodes nothing (its Metal objects are only borrowed), with a job's
/// timestamp entries (`stamps`, used up as a list writes them).
pub(crate) struct Null12<B> {
    stamps: u32,
    used: u32,
    _b: PhantomData<fn() -> B>,
}

impl<B> Null12<B> {
    /// No counter heap: a timestamp fails the check.
    pub(crate) fn new() -> Self {
        Null12::with_stamps(0)
    }

    /// The executor gives jobs heaps of `stamps` entries (0: none, the device's tick rate is not
    /// the front's: `mtl4::timestamp_heap`).
    pub(crate) fn with_stamps(stamps: u32) -> Self {
        Null12 {
            stamps,
            used: 0,
            _b: PhantomData,
        }
    }
}

/// Data pages that store nothing and hand out increasing, aligned addresses.
pub(crate) struct NullPages(u64);

impl NullPages {
    pub(crate) fn new() -> Self {
        NullPages(1 << 32)
    }
}

impl DataPages for NullPages {
    fn write(&mut self, bytes: &[u8], align: u64) -> Option<u64> {
        let at = self.0.checked_next_multiple_of(align.max(1))?;
        self.0 = at.checked_add(bytes.len() as u64)?;
        Some(at)
    }
}

impl<B: Backend12> Enc12 for Null12<B> {
    type B = B;

    fn begin_buffer(&mut self) {}
    fn use_residency(&mut self) {}
    fn end_buffer(&mut self) {}
    fn open_render(&mut self, _desc: &PassDesc<'_, B>) -> bool {
        true
    }
    fn open_compute(&mut self) -> bool {
        true
    }
    fn end_encoder(&mut self) {}
    fn queue_barrier(&mut self, _after: Stages, _before: Stages, _vis: Visibility) {}
    fn encoder_barrier(&mut self, _after: Stages, _before: Stages, _vis: Visibility) {}
    fn set_address(&mut self, _index: u32, _addr: u64) {}
    fn set_vertex_buffer(&mut self, _index: u32, _addr: u64, _stride: u32) {}
    fn set_sampler(&mut self, _index: u32, _id: u64) {}
    fn set_render_pso(&mut self, _pso: &B::RenderPso) {}
    fn set_depth_stencil(&mut self, _ds: Option<&B::DepthStencil>) {}
    fn set_raster(&mut self, _r: &Raster) {}
    fn set_viewports(&mut self, _v: &[Viewport]) {}
    fn set_scissors(&mut self, _s: &[Scissor]) {}
    fn set_blend_color(&mut self, _rgba: [f32; 4]) {}
    fn set_stencil_ref(&mut self, _front: u32, _back: u32) {}
    fn set_depth_bounds(&mut self, _min: f32, _max: f32) {}
    fn set_store(&mut self, _att: Attachment, _action: StoreAction) {}
    fn draw(&mut self, _prim: Prim, _start: u32, _count: u32, _instances: u32, _base: u32) {}
    fn draw_indexed(
        &mut self,
        _prim: Prim,
        _ty: IndexType,
        _index_addr: u64,
        _index_len: u64,
        _count: u32,
        _instances: u32,
        _base_vertex: i32,
        _base_instance: u32,
    ) {
    }
    fn draw_indirect(&mut self, _prim: Prim, _args: u64) {}
    fn draw_indexed_indirect(
        &mut self,
        _prim: Prim,
        _ty: IndexType,
        _index_addr: u64,
        _index_len: u64,
        _args: u64,
    ) {
    }
    fn draw_mesh(&mut self, _groups: [u32; 3], _object: [u32; 3], _mesh: [u32; 3]) {}
    fn draw_mesh_indirect(&mut self, _args: u64, _object: [u32; 3], _mesh: [u32; 3]) {}
    fn set_compute_pso(&mut self, _pso: &B::ComputePso) {}
    fn dispatch(&mut self, _groups: [u32; 3], _threads: [u32; 3]) {}
    fn dispatch_indirect(&mut self, _args: u64, _threads: [u32; 3]) {}
    fn copy_buffer(
        &mut self,
        _src: &B::Buffer,
        _src_off: u64,
        _dst: &B::Buffer,
        _dst_off: u64,
        _len: u64,
    ) {
    }
    fn copy_texture(
        &mut self,
        _src: Sub<'_, B>,
        _origin: [u32; 3],
        _size: [u32; 3],
        _dst: Sub<'_, B>,
        _dst_origin: [u32; 3],
    ) {
    }
    fn copy_buffer_to_texture(
        &mut self,
        _src: &B::Buffer,
        _layout: BufImage,
        _size: [u32; 3],
        _dst: Sub<'_, B>,
        _dst_origin: [u32; 3],
    ) {
    }
    fn copy_texture_to_buffer(
        &mut self,
        _src: Sub<'_, B>,
        _origin: [u32; 3],
        _size: [u32; 3],
        _dst: &B::Buffer,
        _layout: BufImage,
    ) {
    }
    fn fill_buffer(&mut self, _buf: &B::Buffer, _off: u64, _len: u64, _value: u8) {}
    fn write_timestamp(&mut self, _heap: &B::CounterHeap, _index: u32) {}
    fn set_visibility_mode(&mut self, _mode: VisMode, _offset: u64) {}
    /// Past the job heap's entries (or without one) a timestamp fails the check
    /// (`Cause::TimestampHeap`), as it does in a job.
    fn timestamp(&mut self) -> Option<u32> {
        let i = self.used;
        (i < self.stamps).then(|| {
            self.used += 1;
            i
        })
    }

    fn dry(&self) -> bool {
        true
    }
    fn stamp_fence(&mut self) {}
    fn resolve_timestamps(&mut self, _first: u32, _n: u32, _dst: &B::Buffer, _offset: u64) {}
}

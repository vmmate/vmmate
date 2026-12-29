//! Cmd12: the D3D12-native command stream (docs/designs/d3d12-mtl4.md §5.2).
//!
//! A closed D3D12 command list is a sequence of Cmd12 records in memory owned by its command
//! allocator (the PE side's arena pages). `Ext::ListClosed` names the byte ranges; the
//! executor reads them in place and encodes the list into one Metal 4 command buffer.
//!
//! ## Framing
//!
//! Every record is a 4-byte header, then its payload:
//!
//! | bytes | field |
//! |---|---|
//! | 0-1 | opcode (u16, little-endian) |
//! | 2-3 | record length in 4-byte words, header included (u16, ≥ 1) |
//!
//! Records are 4-aligned, little-endian, with explicit widths only (no `usize`, no padding
//! inside a payload), so i686 and 64-bit producers write the same bytes. A record never spans
//! two arena ranges. The largest record is `u16::MAX` words ([`MAX_RECORD`] bytes).
//!
//! Field types below: `u32`, `i32`, `f32` and `u64` are little-endian scalars (`u64` fields are
//! only 4-aligned); `bool32` is a `u32` that is 0 or 1; `list<T>` is a `u32` count followed by
//! the items; `bind` is a `u32`, 0 graphics, 1 compute. Ids are executor object ids (minted by
//! the device recorder's counter; 0 is "none" where the field allows it). `va` fields are D3D12
//! GPU virtual addresses; the executor maps them to Metal addresses (`Ext::Va12`).
//!
//! ## Opcodes
//!
//! | op | record | payload |
//! |---|---|---|
//! | 0x01 | SetPso | pso id (0 = none) |
//! | 0x02 | SetRootSig | bind, root signature id (0 = none) |
//! | 0x03 | RootConsts | bind, param (< 64), first dword, list<u32> values (1..; first + count ≤ 64) |
//! | 0x04 | RootView | bind, param, va u64 (root CBV/SRV/UAV) |
//! | 0x05 | RootTable | bind, param, descriptor heap id (≠ 0), first descriptor index in that heap (< 1,000,000) |
//! | 0x06 | SetHeaps | CBV/SRV/UAV heap id, sampler heap id (0 = none) |
//! | 0x07 | Topology | D3D_PRIMITIVE_TOPOLOGY (≤ 64) |
//! | 0x08 | VertexBuffers | first slot, list<{va u64, size u32, stride u32}> (first + count ≤ 32) |
//! | 0x09 | IndexBuffer | va u64 (0 = unbound), size u32, DXGI format (R16_UINT 57, R32_UINT 42; 0 only when unbound) |
//! | 0x0A | Viewports | list<{x, y, width, height, min depth, max depth: f32}> (≤ 16) |
//! | 0x0B | Scissors | list<rect {left, top, right, bottom: i32}> (≤ 16) |
//! | 0x0C | BlendFactor | 4 × f32 |
//! | 0x0D | StencilRef | u32 |
//! | 0x0E | DepthBounds | min f32, max f32 |
//! | 0x0F | Targets | list<u32> RTV view ids (≤ 8, 0 = empty slot), DSV view id (0 = none), flags (1 read-only depth, 2 read-only stencil) |
//! | 0x20 | ClearRtv | RTV view id, 4 × f32 colour, list<rect> (≤ 256, empty = whole view) |
//! | 0x21 | ClearDsv | DSV view id, flags (1 depth, 2 stencil; 1..=3), depth f32, stencil u32 (≤ 255), list<rect> |
//! | 0x22 | ClearUav | UAV view id, bool32 uint (0: the values are f32 bits), 4 × u32 values, list<rect> |
//! | 0x23 | DiscardResource | resource id, first subresource, subresource count ([`ALL`] = every one) |
//! | 0x24 | DiscardView | RTV or DSV view id (a render pass's DISCARD access) |
//! | 0x25 | BeginPass | D3D12_RENDER_PASS_FLAGS (≤ 0x1f; 2 suspending, 4 resuming); the targets, clears and discards follow as their own records |
//! | 0x26 | EndPass | (empty) |
//! | 0x30 | Draw | vertices, instances, first vertex, first instance |
//! | 0x31 | DrawIndexed | indices, instances, first index, base vertex i32, first instance |
//! | 0x32 | Dispatch | x, y, z thread groups (each ≤ 65535) |
//! | 0x33 | DispatchMesh | x, y, z (each ≤ 65535, product ≤ 2^22) |
//! | 0x34 | ExecuteIndirect | byte stride, max commands, args buffer id, args offset u64, count buffer id (0 = none), count offset u64, list<{type (≤ 11), a, b, c: u32}> argument descs (1..=32; a, b, c are the type's union fields in order) |
//! | 0x40 | Barriers | list<{kind (0 transition, 1 aliasing, 2 UAV), flags (1 begin only, 2 end only), resource id, resource-after id (aliasing), subresource, state before, state after}> (≤ 1024), one record per ResourceBarrier call |
//! | 0x41 | Barriers12 | list<{kind (0 global, 1 texture, 2 buffer), sync before/after, access before/after, layout before/after, resource id, 6 × u32 subresource range, texture flags, offset u64, size u64}> (≤ 1024), one record per enhanced barrier group |
//! | 0x50 | CopyBuffer | dst id, dst offset u64, src id, src offset u64, bytes u64 |
//! | 0x51 | CopyTexture | dst loc, dst x/y/z, src loc, bool32 has box, box (left, top, front, right, bottom, back; zeros without a box); loc = {resource id, kind (0 subresource, 1 placed footprint), subresource, offset u64, format, width, height, depth, row pitch} |
//! | 0x52 | CopyResource | dst id, src id |
//! | 0x53 | Resolve | dst id, dst subresource, src id, src subresource, DXGI format |
//! | 0x58 | BeginQuery | query heap id (the executor buffer holding the heap's results, 8 bytes per query), D3D12_QUERY_TYPE (≤ 10), index |
//! | 0x59 | EndQuery | query heap id, type, index (a timestamp is an EndQuery of type 2) |
//! | 0x5A | ResolveQuery | query heap id, type, first, count, dst buffer id, dst offset u64 |
//! | 0x5B | Predicate | buffer id (0 = predication off), offset u64, op (0 equal zero, 1 not equal zero) |
//!
//! ## Decoding
//!
//! [`Reader12`] copies each record out of the (shared, producer-writable) bytes exactly once,
//! then validates the private copy: length, opcode, counts, enum values and id ranges
//! ([`Limits`]). The first malformed record ends the stream with an [`Error12`]; nothing here
//! panics on any input. [`Writer`] refuses to write a record the reader would refuse (apart
//! from ids above the reader's limit), so a well-formed producer never trips the consumer.
//! Decoding is canonical: a decoded record re-encodes to the bytes it came from.

use alloc::vec::Vec;
use core::marker::PhantomData;
use core::ptr;

use crate::wire::{Counter, DecodeError, Item, List, Reader, Sink};

/// Bytes of a record header.
pub const HEADER: usize = 4;
/// Largest record, header included.
pub const MAX_RECORD: usize = u16::MAX as usize * 4;
/// "Every subresource" in [`Cmd12::DiscardResource`].
pub const ALL: u32 = u32::MAX;

pub mod op {
    pub const SET_PSO: u16 = 0x01;
    pub const SET_ROOT_SIG: u16 = 0x02;
    pub const ROOT_CONSTS: u16 = 0x03;
    pub const ROOT_VIEW: u16 = 0x04;
    pub const ROOT_TABLE: u16 = 0x05;
    pub const SET_HEAPS: u16 = 0x06;
    pub const TOPOLOGY: u16 = 0x07;
    pub const VERTEX_BUFFERS: u16 = 0x08;
    pub const INDEX_BUFFER: u16 = 0x09;
    pub const VIEWPORTS: u16 = 0x0A;
    pub const SCISSORS: u16 = 0x0B;
    pub const BLEND_FACTOR: u16 = 0x0C;
    pub const STENCIL_REF: u16 = 0x0D;
    pub const DEPTH_BOUNDS: u16 = 0x0E;
    pub const TARGETS: u16 = 0x0F;
    pub const CLEAR_RTV: u16 = 0x20;
    pub const CLEAR_DSV: u16 = 0x21;
    pub const CLEAR_UAV: u16 = 0x22;
    pub const DISCARD_RESOURCE: u16 = 0x23;
    pub const DISCARD_VIEW: u16 = 0x24;
    pub const BEGIN_PASS: u16 = 0x25;
    pub const END_PASS: u16 = 0x26;
    pub const DRAW: u16 = 0x30;
    pub const DRAW_INDEXED: u16 = 0x31;
    pub const DISPATCH: u16 = 0x32;
    pub const DISPATCH_MESH: u16 = 0x33;
    pub const EXECUTE_INDIRECT: u16 = 0x34;
    pub const BARRIERS: u16 = 0x40;
    pub const BARRIERS12: u16 = 0x41;
    pub const COPY_BUFFER: u16 = 0x50;
    pub const COPY_TEXTURE: u16 = 0x51;
    pub const COPY_RESOURCE: u16 = 0x52;
    pub const RESOLVE: u16 = 0x53;
    pub const BEGIN_QUERY: u16 = 0x58;
    pub const END_QUERY: u16 = 0x59;
    pub const RESOLVE_QUERY: u16 = 0x5A;
    pub const PREDICATE: u16 = 0x5B;
}

/// Count and range limits the reader enforces (and the writer checks before writing).
pub mod limits {
    /// Root parameters and root signature dwords (D3D12: 64 dwords).
    pub const ROOT_DWORDS: u32 = 64;
    /// D3D12_IA_VERTEX_INPUT_RESOURCE_SLOT_COUNT.
    pub const VERTEX_BUFFERS: u32 = 32;
    pub const VIEWPORTS: u32 = 16;
    pub const RENDER_TARGETS: u32 = 8;
    /// Rectangles per clear record (the front splits longer lists).
    pub const CLEAR_RECTS: u32 = 256;
    /// Barriers per record (the front splits longer batches).
    pub const BARRIERS: u32 = 1024;
    /// Argument descs of one command signature.
    pub const INDIRECT_ARGS: u32 = 32;
    /// Last D3D_PRIMITIVE_TOPOLOGY (32-control-point patch list).
    pub const TOPOLOGY: u32 = 64;
    /// Descriptor index in a heap (as `cmd::limits::HEAP_DESCRIPTORS`).
    pub const HEAP_INDEX: u32 = crate::cmd::limits::HEAP_DESCRIPTORS;
    /// Thread groups per dimension.
    pub const GROUPS: u32 = 65535;
    /// Mesh grid (x × y × z).
    pub const MESH_GRID: u64 = 1 << 22;
    /// Last D3D12_QUERY_TYPE (PIPELINE_STATISTICS1).
    pub const QUERY_TYPE: u32 = 10;
    /// Last D3D12_INDIRECT_ARGUMENT_TYPE (INCREMENTING_CONSTANT).
    pub const INDIRECT_ARG_TYPE: u32 = 11;
}

/// D3D12 query type of a timestamp.
pub const QUERY_TIMESTAMP: u32 = 2;
/// Timestamp entries in each job's counter heap on the consumer: a chain of lists (a pass
/// suspended in one and resumed in the next) goes into one job, so the producer replays a chain
/// whose timestamps add up past it (its lists would be lost).
pub const STAMPS_PER_JOB: u32 = 4096;
/// DXGI_FORMAT_R32_UINT and DXGI_FORMAT_R16_UINT (index buffers).
pub const FORMAT_R32_UINT: u32 = 42;
pub const FORMAT_R16_UINT: u32 = 57;

/// Pipeline bind point of a root-signature command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Bind {
    Graphics = 0,
    Compute = 1,
}

/// One vertex buffer view.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VbView {
    pub va: u64,
    pub size: u32,
    pub stride: u32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Viewport {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    pub min_depth: f32,
    pub max_depth: f32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

/// D3D12_RESOURCE_BARRIER_TYPE.
pub mod barrier {
    pub const TRANSITION: u32 = 0;
    pub const ALIASING: u32 = 1;
    pub const UAV: u32 = 2;
}

/// One legacy D3D12_RESOURCE_BARRIER.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Barrier {
    /// [`barrier`] kind.
    pub kind: u32,
    /// D3D12_RESOURCE_BARRIER_FLAGS (1 begin only, 2 end only).
    pub flags: u32,
    /// Transition and UAV: the resource (UAV: 0 = every UAV access). Aliasing: the resource
    /// before (0 = any).
    pub resource: u32,
    /// Aliasing: the resource after (0 = any). Otherwise 0.
    pub after_resource: u32,
    pub subresource: u32,
    pub before: u32,
    pub after: u32,
}

/// D3D12_BARRIER_TYPE.
pub mod barrier12 {
    pub const GLOBAL: u32 = 0;
    pub const TEXTURE: u32 = 1;
    pub const BUFFER: u32 = 2;
}

/// One enhanced barrier (D3D12_GLOBAL_BARRIER, D3D12_TEXTURE_BARRIER or D3D12_BUFFER_BARRIER).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Barrier12 {
    /// [`barrier12`] kind.
    pub kind: u32,
    pub sync_before: u32,
    pub sync_after: u32,
    pub access_before: u32,
    pub access_after: u32,
    /// Texture barriers only (0 otherwise).
    pub layout_before: u32,
    pub layout_after: u32,
    /// Texture and buffer barriers (0 for global ones).
    pub resource: u32,
    /// D3D12_BARRIER_SUBRESOURCE_RANGE: index or first mip, mips, first array slice, slices,
    /// first plane, planes (texture barriers).
    pub subresources: [u32; 6],
    /// D3D12_TEXTURE_BARRIER_FLAGS (texture barriers).
    pub flags: u32,
    /// Buffer barriers: the byte range.
    pub offset: u64,
    pub size: u64,
}

/// One D3D12_INDIRECT_ARGUMENT_DESC: the type and up to three of its union's u32s.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IndirectArg {
    /// D3D12_INDIRECT_ARGUMENT_TYPE.
    pub kind: u32,
    pub a: u32,
    pub b: u32,
    pub c: u32,
}

/// A copy location (D3D12_TEXTURE_COPY_LOCATION).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TexLoc {
    pub resource: u32,
    /// 0 subresource index, 1 placed footprint.
    pub kind: u32,
    pub subresource: u32,
    pub offset: u64,
    pub format: u32,
    pub width: u32,
    pub height: u32,
    pub depth: u32,
    pub row_pitch: u32,
}

/// One Cmd12 record. Producer side: arrays are `List::Slice`; consumer side: `List::Wire` over
/// the reader's private copy. Field meanings: the module doc's opcode table.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Cmd12<'a> {
    SetPso {
        pso: u32,
    },
    SetRootSig {
        bind: Bind,
        sig: u32,
    },
    RootConsts {
        bind: Bind,
        param: u32,
        first: u32,
        values: List<'a, u32>,
    },
    RootView {
        bind: Bind,
        param: u32,
        va: u64,
    },
    RootTable {
        bind: Bind,
        param: u32,
        heap: u32,
        index: u32,
    },
    SetHeaps {
        res: u32,
        smp: u32,
    },
    Topology(u32),
    VertexBuffers {
        first: u32,
        views: List<'a, VbView>,
    },
    IndexBuffer {
        va: u64,
        size: u32,
        format: u32,
    },
    Viewports(List<'a, Viewport>),
    Scissors(List<'a, Rect>),
    BlendFactor([f32; 4]),
    StencilRef(u32),
    DepthBounds {
        min: f32,
        max: f32,
    },
    Targets {
        rtvs: List<'a, u32>,
        dsv: u32,
        flags: u32,
    },
    ClearRtv {
        view: u32,
        color: [f32; 4],
        rects: List<'a, Rect>,
    },
    ClearDsv {
        view: u32,
        flags: u32,
        depth: f32,
        stencil: u32,
        rects: List<'a, Rect>,
    },
    ClearUav {
        view: u32,
        uint: bool,
        values: [u32; 4],
        rects: List<'a, Rect>,
    },
    DiscardResource {
        resource: u32,
        first: u32,
        count: u32,
    },
    DiscardView {
        view: u32,
    },
    BeginPass {
        flags: u32,
    },
    EndPass,
    Draw {
        vertices: u32,
        instances: u32,
        first_vertex: u32,
        first_instance: u32,
    },
    DrawIndexed {
        indices: u32,
        instances: u32,
        first_index: u32,
        base_vertex: i32,
        first_instance: u32,
    },
    Dispatch {
        x: u32,
        y: u32,
        z: u32,
    },
    DispatchMesh {
        x: u32,
        y: u32,
        z: u32,
    },
    ExecuteIndirect {
        stride: u32,
        max: u32,
        args: u32,
        args_offset: u64,
        count: u32,
        count_offset: u64,
        sig: List<'a, IndirectArg>,
    },
    Barriers(List<'a, Barrier>),
    Barriers12(List<'a, Barrier12>),
    CopyBuffer {
        dst: u32,
        dst_offset: u64,
        src: u32,
        src_offset: u64,
        size: u64,
    },
    CopyTexture {
        dst: TexLoc,
        at: [u32; 3],
        src: TexLoc,
        src_box: Option<[u32; 6]>,
    },
    CopyResource {
        dst: u32,
        src: u32,
    },
    Resolve {
        dst: u32,
        dst_sub: u32,
        src: u32,
        src_sub: u32,
        format: u32,
    },
    BeginQuery {
        heap: u32,
        kind: u32,
        index: u32,
    },
    EndQuery {
        heap: u32,
        kind: u32,
        index: u32,
    },
    ResolveQuery {
        heap: u32,
        kind: u32,
        first: u32,
        count: u32,
        dst: u32,
        dst_offset: u64,
    },
    Predicate {
        buffer: u32,
        offset: u64,
        op: u32,
    },
}

/// What the reader accepts beyond the format itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// Largest executor object id (the device recorder's counter when the list closed).
    pub max_id: u32,
}

impl Limits {
    /// Any id: the format checks only.
    pub const ANY: Limits = Limits { max_id: u32::MAX };
}

/// A rejected record and its byte offset in the range.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Error12 {
    pub offset: u32,
    pub err: DecodeError,
}

/// Why [`Writer::push`] refused a record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EncodeError {
    /// Larger than [`MAX_RECORD`].
    TooLarge { opcode: u16, len: usize },
    /// The record breaks a count or value rule the reader enforces.
    Invalid(DecodeError),
}

fn get_bind(r: &mut Reader<'_>) -> Result<Bind, DecodeError> {
    match r.u32()? {
        0 => Ok(Bind::Graphics),
        1 => Ok(Bind::Compute),
        _ => Err(r.bad("bind")),
    }
}

fn get_bool(r: &mut Reader<'_>, field: &'static str) -> Result<bool, DecodeError> {
    match r.u32()? {
        0 => Ok(false),
        1 => Ok(true),
        _ => Err(r.bad(field)),
    }
}

fn put_f4<S: Sink>(s: &mut S, v: &[f32; 4]) {
    for x in v {
        s.f32(*x);
    }
}

/// A clear's rects in its shape: the executor clears natively only when one rect covers the
/// whole target, so their values (not only their count) decide its verdict.
fn clear_rects<S: Sink>(s: &mut S, rects: List<'_, Rect>) {
    s.u32(u32::try_from(rects.len()).unwrap_or(u32::MAX));
    for r in rects.iter() {
        for v in [r.left, r.top, r.right, r.bottom] {
            s.i32(v);
        }
    }
}

fn get_f4(r: &mut Reader<'_>) -> Result<[f32; 4], DecodeError> {
    Ok([r.f32()?, r.f32()?, r.f32()?, r.f32()?])
}

fn get_words<const N: usize>(r: &mut Reader<'_>) -> Result<[u32; N], DecodeError> {
    let mut v = [0u32; N];
    for x in &mut v {
        *x = r.u32()?;
    }
    Ok(v)
}

impl<'a> Item<'a> for VbView {
    fn encode<S: Sink>(&self, s: &mut S) {
        s.u64(self.va);
        s.u32(self.size);
        s.u32(self.stride);
    }
    fn decode(r: &mut Reader<'a>) -> Result<Self, DecodeError> {
        Ok(VbView {
            va: r.u64()?,
            size: r.u32()?,
            stride: r.u32()?,
        })
    }
}

impl<'a> Item<'a> for Viewport {
    fn encode<S: Sink>(&self, s: &mut S) {
        for v in [
            self.x,
            self.y,
            self.width,
            self.height,
            self.min_depth,
            self.max_depth,
        ] {
            s.f32(v);
        }
    }
    fn decode(r: &mut Reader<'a>) -> Result<Self, DecodeError> {
        Ok(Viewport {
            x: r.f32()?,
            y: r.f32()?,
            width: r.f32()?,
            height: r.f32()?,
            min_depth: r.f32()?,
            max_depth: r.f32()?,
        })
    }
}

impl<'a> Item<'a> for Rect {
    fn encode<S: Sink>(&self, s: &mut S) {
        for v in [self.left, self.top, self.right, self.bottom] {
            s.i32(v);
        }
    }
    fn decode(r: &mut Reader<'a>) -> Result<Self, DecodeError> {
        Ok(Rect {
            left: r.i32()?,
            top: r.i32()?,
            right: r.i32()?,
            bottom: r.i32()?,
        })
    }
}

impl<'a> Item<'a> for Barrier {
    fn encode<S: Sink>(&self, s: &mut S) {
        for v in [
            self.kind,
            self.flags,
            self.resource,
            self.after_resource,
            self.subresource,
            self.before,
            self.after,
        ] {
            s.u32(v);
        }
    }
    fn decode(r: &mut Reader<'a>) -> Result<Self, DecodeError> {
        let b = Barrier {
            kind: r.u32()?,
            flags: r.u32()?,
            resource: r.u32()?,
            after_resource: r.u32()?,
            subresource: r.u32()?,
            before: r.u32()?,
            after: r.u32()?,
        };
        if b.kind > barrier::UAV || b.flags > 3 {
            return Err(r.bad("barrier"));
        }
        Ok(b)
    }
}

impl<'a> Item<'a> for Barrier12 {
    fn encode<S: Sink>(&self, s: &mut S) {
        for v in [
            self.kind,
            self.sync_before,
            self.sync_after,
            self.access_before,
            self.access_after,
            self.layout_before,
            self.layout_after,
            self.resource,
        ] {
            s.u32(v);
        }
        for v in self.subresources {
            s.u32(v);
        }
        s.u32(self.flags);
        s.u64(self.offset);
        s.u64(self.size);
    }
    fn decode(r: &mut Reader<'a>) -> Result<Self, DecodeError> {
        let b = Barrier12 {
            kind: r.u32()?,
            sync_before: r.u32()?,
            sync_after: r.u32()?,
            access_before: r.u32()?,
            access_after: r.u32()?,
            layout_before: r.u32()?,
            layout_after: r.u32()?,
            resource: r.u32()?,
            subresources: get_words(r)?,
            flags: r.u32()?,
            offset: r.u64()?,
            size: r.u64()?,
        };
        if b.kind > barrier12::BUFFER {
            return Err(r.bad("barrier12 kind"));
        }
        Ok(b)
    }
}

impl<'a> Item<'a> for IndirectArg {
    fn encode<S: Sink>(&self, s: &mut S) {
        for v in [self.kind, self.a, self.b, self.c] {
            s.u32(v);
        }
    }
    fn decode(r: &mut Reader<'a>) -> Result<Self, DecodeError> {
        let a = IndirectArg {
            kind: r.u32()?,
            a: r.u32()?,
            b: r.u32()?,
            c: r.u32()?,
        };
        if a.kind > limits::INDIRECT_ARG_TYPE {
            return Err(r.bad("indirect arg type"));
        }
        Ok(a)
    }
}

impl TexLoc {
    fn encode<S: Sink>(&self, s: &mut S) {
        s.u32(self.resource);
        s.u32(self.kind);
        s.u32(self.subresource);
        s.u64(self.offset);
        for v in [
            self.format,
            self.width,
            self.height,
            self.depth,
            self.row_pitch,
        ] {
            s.u32(v);
        }
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, DecodeError> {
        let l = TexLoc {
            resource: r.u32()?,
            kind: r.u32()?,
            subresource: r.u32()?,
            offset: r.u64()?,
            format: r.u32()?,
            width: r.u32()?,
            height: r.u32()?,
            depth: r.u32()?,
            row_pitch: r.u32()?,
        };
        if l.kind > 1 {
            return Err(r.bad("copy location kind"));
        }
        Ok(l)
    }
}

/// A hash of the structure of a list's records ([`Cmd12::shape`]): each `put` is folded in 8
/// bytes at a time (one multiply per word, not per byte, review F), with its length.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Shape(pub u64);

impl Default for Shape {
    fn default() -> Self {
        Shape(0xcbf2_9ce4_8422_2325)
    }
}

impl Shape {
    fn mix(&mut self, w: u64) {
        self.0 = (self.0.rotate_left(5) ^ w).wrapping_mul(0x517c_c1b7_2722_0a95);
    }
}

impl Sink for Shape {
    fn put(&mut self, bytes: &[u8]) {
        self.mix(bytes.len() as u64);
        let (words, rest) = bytes.as_chunks::<8>();
        for w in words {
            self.mix(u64::from_le_bytes(*w));
        }
        if !rest.is_empty() {
            let mut w = [0u8; 8];
            w[..rest.len()].copy_from_slice(rest);
            self.mix(u64::from_le_bytes(w));
        }
    }
}

impl<'a> Cmd12<'a> {
    pub fn opcode(&self) -> u16 {
        match self {
            Cmd12::SetPso { .. } => op::SET_PSO,
            Cmd12::SetRootSig { .. } => op::SET_ROOT_SIG,
            Cmd12::RootConsts { .. } => op::ROOT_CONSTS,
            Cmd12::RootView { .. } => op::ROOT_VIEW,
            Cmd12::RootTable { .. } => op::ROOT_TABLE,
            Cmd12::SetHeaps { .. } => op::SET_HEAPS,
            Cmd12::Topology(_) => op::TOPOLOGY,
            Cmd12::VertexBuffers { .. } => op::VERTEX_BUFFERS,
            Cmd12::IndexBuffer { .. } => op::INDEX_BUFFER,
            Cmd12::Viewports(_) => op::VIEWPORTS,
            Cmd12::Scissors(_) => op::SCISSORS,
            Cmd12::BlendFactor(_) => op::BLEND_FACTOR,
            Cmd12::StencilRef(_) => op::STENCIL_REF,
            Cmd12::DepthBounds { .. } => op::DEPTH_BOUNDS,
            Cmd12::Targets { .. } => op::TARGETS,
            Cmd12::ClearRtv { .. } => op::CLEAR_RTV,
            Cmd12::ClearDsv { .. } => op::CLEAR_DSV,
            Cmd12::ClearUav { .. } => op::CLEAR_UAV,
            Cmd12::DiscardResource { .. } => op::DISCARD_RESOURCE,
            Cmd12::DiscardView { .. } => op::DISCARD_VIEW,
            Cmd12::BeginPass { .. } => op::BEGIN_PASS,
            Cmd12::EndPass => op::END_PASS,
            Cmd12::Draw { .. } => op::DRAW,
            Cmd12::DrawIndexed { .. } => op::DRAW_INDEXED,
            Cmd12::Dispatch { .. } => op::DISPATCH,
            Cmd12::DispatchMesh { .. } => op::DISPATCH_MESH,
            Cmd12::ExecuteIndirect { .. } => op::EXECUTE_INDIRECT,
            Cmd12::Barriers(_) => op::BARRIERS,
            Cmd12::Barriers12(_) => op::BARRIERS12,
            Cmd12::CopyBuffer { .. } => op::COPY_BUFFER,
            Cmd12::CopyTexture { .. } => op::COPY_TEXTURE,
            Cmd12::CopyResource { .. } => op::COPY_RESOURCE,
            Cmd12::Resolve { .. } => op::RESOLVE,
            Cmd12::BeginQuery { .. } => op::BEGIN_QUERY,
            Cmd12::EndQuery { .. } => op::END_QUERY,
            Cmd12::ResolveQuery { .. } => op::RESOLVE_QUERY,
            Cmd12::Predicate { .. } => op::PREDICATE,
        }
    }

    /// Writes the payload (no header).
    pub fn encode_payload<S: Sink>(&self, s: &mut S) {
        match *self {
            Cmd12::SetPso { pso } => s.u32(pso),
            Cmd12::SetRootSig { bind, sig } => {
                s.u32(bind as u32);
                s.u32(sig);
            }
            Cmd12::RootConsts {
                bind,
                param,
                first,
                values,
            } => {
                s.u32(bind as u32);
                s.u32(param);
                s.u32(first);
                values.encode(s);
            }
            Cmd12::RootView { bind, param, va } => {
                s.u32(bind as u32);
                s.u32(param);
                s.u64(va);
            }
            Cmd12::RootTable {
                bind,
                param,
                heap,
                index,
            } => {
                for v in [bind as u32, param, heap, index] {
                    s.u32(v);
                }
            }
            Cmd12::SetHeaps { res, smp } => {
                s.u32(res);
                s.u32(smp);
            }
            Cmd12::Topology(t) => s.u32(t),
            Cmd12::VertexBuffers { first, views } => {
                s.u32(first);
                views.encode(s);
            }
            Cmd12::IndexBuffer { va, size, format } => {
                s.u64(va);
                s.u32(size);
                s.u32(format);
            }
            Cmd12::Viewports(v) => v.encode(s),
            Cmd12::Scissors(v) => v.encode(s),
            Cmd12::BlendFactor(f) => put_f4(s, &f),
            Cmd12::StencilRef(v) => s.u32(v),
            Cmd12::DepthBounds { min, max } => {
                s.f32(min);
                s.f32(max);
            }
            Cmd12::Targets { rtvs, dsv, flags } => {
                rtvs.encode(s);
                s.u32(dsv);
                s.u32(flags);
            }
            Cmd12::ClearRtv { view, color, rects } => {
                s.u32(view);
                put_f4(s, &color);
                rects.encode(s);
            }
            Cmd12::ClearDsv {
                view,
                flags,
                depth,
                stencil,
                rects,
            } => {
                s.u32(view);
                s.u32(flags);
                s.f32(depth);
                s.u32(stencil);
                rects.encode(s);
            }
            Cmd12::ClearUav {
                view,
                uint,
                values,
                rects,
            } => {
                s.u32(view);
                s.u32(uint as u32);
                for v in values {
                    s.u32(v);
                }
                rects.encode(s);
            }
            Cmd12::DiscardResource {
                resource,
                first,
                count,
            } => {
                for v in [resource, first, count] {
                    s.u32(v);
                }
            }
            Cmd12::DiscardView { view } => s.u32(view),
            Cmd12::BeginPass { flags } => s.u32(flags),
            Cmd12::EndPass => {}
            Cmd12::Draw {
                vertices,
                instances,
                first_vertex,
                first_instance,
            } => {
                for v in [vertices, instances, first_vertex, first_instance] {
                    s.u32(v);
                }
            }
            Cmd12::DrawIndexed {
                indices,
                instances,
                first_index,
                base_vertex,
                first_instance,
            } => {
                s.u32(indices);
                s.u32(instances);
                s.u32(first_index);
                s.i32(base_vertex);
                s.u32(first_instance);
            }
            Cmd12::Dispatch { x, y, z } | Cmd12::DispatchMesh { x, y, z } => {
                for v in [x, y, z] {
                    s.u32(v);
                }
            }
            Cmd12::ExecuteIndirect {
                stride,
                max,
                args,
                args_offset,
                count,
                count_offset,
                sig,
            } => {
                s.u32(stride);
                s.u32(max);
                s.u32(args);
                s.u64(args_offset);
                s.u32(count);
                s.u64(count_offset);
                sig.encode(s);
            }
            Cmd12::Barriers(b) => b.encode(s),
            Cmd12::Barriers12(b) => b.encode(s),
            Cmd12::CopyBuffer {
                dst,
                dst_offset,
                src,
                src_offset,
                size,
            } => {
                s.u32(dst);
                s.u64(dst_offset);
                s.u32(src);
                s.u64(src_offset);
                s.u64(size);
            }
            Cmd12::CopyTexture {
                dst,
                at,
                src,
                src_box,
            } => {
                dst.encode(s);
                for v in at {
                    s.u32(v);
                }
                src.encode(s);
                s.u32(src_box.is_some() as u32);
                for v in src_box.unwrap_or_default() {
                    s.u32(v);
                }
            }
            Cmd12::CopyResource { dst, src } => {
                s.u32(dst);
                s.u32(src);
            }
            Cmd12::Resolve {
                dst,
                dst_sub,
                src,
                src_sub,
                format,
            } => {
                for v in [dst, dst_sub, src, src_sub, format] {
                    s.u32(v);
                }
            }
            Cmd12::BeginQuery { heap, kind, index } | Cmd12::EndQuery { heap, kind, index } => {
                for v in [heap, kind, index] {
                    s.u32(v);
                }
            }
            Cmd12::ResolveQuery {
                heap,
                kind,
                first,
                count,
                dst,
                dst_offset,
            } => {
                for v in [heap, kind, first, count, dst] {
                    s.u32(v);
                }
                s.u64(dst_offset);
            }
            Cmd12::Predicate { buffer, offset, op } => {
                s.u32(buffer);
                s.u64(offset);
                s.u32(op);
            }
        }
    }

    /// Adds to `s` what the executor's verdict on a list can depend on: the opcode and every
    /// field but the immediates a list re-recorded each frame changes (root constant values,
    /// virtual addresses, descriptor indexes, viewports and scissors, clear values, draw and
    /// dispatch arguments, copy offsets and sizes). A list's shape keys the producer's trust in
    /// it (replay fallback): a verdict depends on the objects a list names, their
    /// kinds and the record structure, and on an immediate only where it breaks a D3D12 rule.
    /// Kept beyond the structure: clear rects (whether one covers its target decides the
    /// native clear), query types and indexes (the visibility offset cap), the predicate op and
    /// buffer, ExecuteIndirect's `max` and the BeginPass flags (suspend and resume), and of the
    /// offsets every verdict reads: the alignment of a ResolveQueryData destination and of a
    /// predicate (8 bytes) and of ExecuteIndirect's argument and count offsets (4 bytes). Left
    /// out: those offsets' values, which fail only outside their buffer (a D3D12 rule break).
    pub fn shape(&self, s: &mut Shape) {
        s.u32(u32::from(self.opcode()));
        let n = |l: usize| u32::try_from(l).unwrap_or(u32::MAX);
        let masked = match *self {
            Cmd12::RootConsts {
                bind,
                param,
                first,
                values,
            } => {
                s.u32(bind as u32);
                s.u32(param);
                s.u32(first);
                s.u32(n(values.len()));
                return;
            }
            Cmd12::RootView { bind, param, .. } => {
                s.u32(bind as u32);
                s.u32(param);
                return;
            }
            Cmd12::RootTable {
                bind, param, heap, ..
            } => {
                s.u32(bind as u32);
                s.u32(param);
                s.u32(heap);
                return;
            }
            Cmd12::VertexBuffers { first, views } => {
                s.u32(first);
                s.u32(n(views.len()));
                for v in views.iter() {
                    s.bool(v.va == 0);
                }
                return;
            }
            Cmd12::IndexBuffer { format, .. } => {
                s.u32(format);
                return;
            }
            Cmd12::Viewports(l) => {
                s.u32(n(l.len()));
                return;
            }
            Cmd12::Scissors(l) => {
                s.u32(n(l.len()));
                return;
            }
            Cmd12::ClearRtv { view, rects, .. } => {
                s.u32(view);
                clear_rects(s, rects);
                return;
            }
            Cmd12::ClearDsv {
                view, flags, rects, ..
            } => {
                s.u32(view);
                s.u32(flags);
                clear_rects(s, rects);
                return;
            }
            Cmd12::ClearUav {
                view, uint, rects, ..
            } => {
                s.u32(view);
                s.bool(uint);
                s.u32(n(rects.len()));
                return;
            }
            Cmd12::BlendFactor(_)
            | Cmd12::StencilRef(_)
            | Cmd12::DepthBounds { .. }
            | Cmd12::Draw { .. }
            | Cmd12::DrawIndexed { .. }
            | Cmd12::Dispatch { .. }
            | Cmd12::DispatchMesh { .. } => return,
            Cmd12::ExecuteIndirect {
                stride,
                max,
                args,
                args_offset,
                count,
                count_offset,
                sig,
            } => Cmd12::ExecuteIndirect {
                stride,
                max,
                args,
                args_offset: args_offset & 3,
                count,
                count_offset: count_offset & 3,
                sig,
            },
            Cmd12::CopyBuffer { dst, src, .. } => Cmd12::CopyBuffer {
                dst,
                dst_offset: 0,
                src,
                src_offset: 0,
                size: 0,
            },
            Cmd12::CopyTexture {
                dst,
                at,
                src,
                src_box,
            } => Cmd12::CopyTexture {
                dst: TexLoc { offset: 0, ..dst },
                at,
                src: TexLoc { offset: 0, ..src },
                src_box,
            },
            Cmd12::ResolveQuery {
                heap,
                kind,
                first,
                count,
                dst,
                dst_offset,
            } => Cmd12::ResolveQuery {
                heap,
                kind,
                first,
                count,
                dst,
                dst_offset: dst_offset & 7,
            },
            Cmd12::Predicate { buffer, offset, op } => Cmd12::Predicate {
                buffer,
                offset: offset & 7,
                op,
            },
            c @ (Cmd12::SetPso { .. }
            | Cmd12::SetRootSig { .. }
            | Cmd12::SetHeaps { .. }
            | Cmd12::Topology(_)
            | Cmd12::Targets { .. }
            | Cmd12::DiscardResource { .. }
            | Cmd12::DiscardView { .. }
            | Cmd12::BeginPass { .. }
            | Cmd12::EndPass
            | Cmd12::Barriers(_)
            | Cmd12::Barriers12(_)
            | Cmd12::CopyResource { .. }
            | Cmd12::Resolve { .. }
            | Cmd12::BeginQuery { .. }
            | Cmd12::EndQuery { .. }) => c,
        };
        masked.encode_payload(s);
    }

    /// Record length in bytes, header included.
    pub fn encoded_len(&self) -> usize {
        let mut c = Counter(HEADER);
        self.encode_payload(&mut c);
        c.0
    }

    /// Decodes one payload: framing, counts and enum values (no id ranges: [`Self::validate`]).
    pub fn decode(opcode: u16, payload: &'a [u8]) -> Result<Cmd12<'a>, DecodeError> {
        let mut r = Reader::new(payload, opcode);
        let r = &mut r;
        let c = match opcode {
            op::SET_PSO => Cmd12::SetPso { pso: r.u32()? },
            op::SET_ROOT_SIG => Cmd12::SetRootSig {
                bind: get_bind(r)?,
                sig: r.u32()?,
            },
            op::ROOT_CONSTS => Cmd12::RootConsts {
                bind: get_bind(r)?,
                param: r.u32()?,
                first: r.u32()?,
                values: List::decode(r, limits::ROOT_DWORDS, "root constants")?,
            },
            op::ROOT_VIEW => Cmd12::RootView {
                bind: get_bind(r)?,
                param: r.u32()?,
                va: r.u64()?,
            },
            op::ROOT_TABLE => Cmd12::RootTable {
                bind: get_bind(r)?,
                param: r.u32()?,
                heap: r.u32()?,
                index: r.u32()?,
            },
            op::SET_HEAPS => Cmd12::SetHeaps {
                res: r.u32()?,
                smp: r.u32()?,
            },
            op::TOPOLOGY => Cmd12::Topology(r.u32()?),
            op::VERTEX_BUFFERS => Cmd12::VertexBuffers {
                first: r.u32()?,
                views: List::decode(r, limits::VERTEX_BUFFERS, "vertex buffers")?,
            },
            op::INDEX_BUFFER => Cmd12::IndexBuffer {
                va: r.u64()?,
                size: r.u32()?,
                format: r.u32()?,
            },
            op::VIEWPORTS => Cmd12::Viewports(List::decode(r, limits::VIEWPORTS, "viewports")?),
            op::SCISSORS => Cmd12::Scissors(List::decode(r, limits::VIEWPORTS, "scissors")?),
            op::BLEND_FACTOR => Cmd12::BlendFactor(get_f4(r)?),
            op::STENCIL_REF => Cmd12::StencilRef(r.u32()?),
            op::DEPTH_BOUNDS => Cmd12::DepthBounds {
                min: r.f32()?,
                max: r.f32()?,
            },
            op::TARGETS => Cmd12::Targets {
                rtvs: List::decode(r, limits::RENDER_TARGETS, "render targets")?,
                dsv: r.u32()?,
                flags: r.u32()?,
            },
            op::CLEAR_RTV => Cmd12::ClearRtv {
                view: r.u32()?,
                color: get_f4(r)?,
                rects: List::decode(r, limits::CLEAR_RECTS, "rects")?,
            },
            op::CLEAR_DSV => Cmd12::ClearDsv {
                view: r.u32()?,
                flags: r.u32()?,
                depth: r.f32()?,
                stencil: r.u32()?,
                rects: List::decode(r, limits::CLEAR_RECTS, "rects")?,
            },
            op::CLEAR_UAV => Cmd12::ClearUav {
                view: r.u32()?,
                uint: get_bool(r, "uint")?,
                values: get_words(r)?,
                rects: List::decode(r, limits::CLEAR_RECTS, "rects")?,
            },
            op::DISCARD_RESOURCE => Cmd12::DiscardResource {
                resource: r.u32()?,
                first: r.u32()?,
                count: r.u32()?,
            },
            op::DISCARD_VIEW => Cmd12::DiscardView { view: r.u32()? },
            op::BEGIN_PASS => Cmd12::BeginPass { flags: r.u32()? },
            op::END_PASS => Cmd12::EndPass,
            op::DRAW => Cmd12::Draw {
                vertices: r.u32()?,
                instances: r.u32()?,
                first_vertex: r.u32()?,
                first_instance: r.u32()?,
            },
            op::DRAW_INDEXED => Cmd12::DrawIndexed {
                indices: r.u32()?,
                instances: r.u32()?,
                first_index: r.u32()?,
                base_vertex: r.i32()?,
                first_instance: r.u32()?,
            },
            op::DISPATCH => Cmd12::Dispatch {
                x: r.u32()?,
                y: r.u32()?,
                z: r.u32()?,
            },
            op::DISPATCH_MESH => Cmd12::DispatchMesh {
                x: r.u32()?,
                y: r.u32()?,
                z: r.u32()?,
            },
            op::EXECUTE_INDIRECT => Cmd12::ExecuteIndirect {
                stride: r.u32()?,
                max: r.u32()?,
                args: r.u32()?,
                args_offset: r.u64()?,
                count: r.u32()?,
                count_offset: r.u64()?,
                sig: List::decode(r, limits::INDIRECT_ARGS, "indirect args")?,
            },
            op::BARRIERS => Cmd12::Barriers(List::decode(r, limits::BARRIERS, "barriers")?),
            op::BARRIERS12 => Cmd12::Barriers12(List::decode(r, limits::BARRIERS, "barriers")?),
            op::COPY_BUFFER => Cmd12::CopyBuffer {
                dst: r.u32()?,
                dst_offset: r.u64()?,
                src: r.u32()?,
                src_offset: r.u64()?,
                size: r.u64()?,
            },
            op::COPY_TEXTURE => {
                let dst = TexLoc::decode(r)?;
                let at = get_words(r)?;
                let src = TexLoc::decode(r)?;
                let has_box = get_bool(r, "has box")?;
                let b: [u32; 6] = get_words(r)?;
                if !has_box && b != [0; 6] {
                    return Err(r.bad("box"));
                }
                Cmd12::CopyTexture {
                    dst,
                    at,
                    src,
                    src_box: has_box.then_some(b),
                }
            }
            op::COPY_RESOURCE => Cmd12::CopyResource {
                dst: r.u32()?,
                src: r.u32()?,
            },
            op::RESOLVE => Cmd12::Resolve {
                dst: r.u32()?,
                dst_sub: r.u32()?,
                src: r.u32()?,
                src_sub: r.u32()?,
                format: r.u32()?,
            },
            op::BEGIN_QUERY => Cmd12::BeginQuery {
                heap: r.u32()?,
                kind: r.u32()?,
                index: r.u32()?,
            },
            op::END_QUERY => Cmd12::EndQuery {
                heap: r.u32()?,
                kind: r.u32()?,
                index: r.u32()?,
            },
            op::RESOLVE_QUERY => Cmd12::ResolveQuery {
                heap: r.u32()?,
                kind: r.u32()?,
                first: r.u32()?,
                count: r.u32()?,
                dst: r.u32()?,
                dst_offset: r.u64()?,
            },
            op::PREDICATE => Cmd12::Predicate {
                buffer: r.u32()?,
                offset: r.u64()?,
                op: r.u32()?,
            },
            _ => return Err(DecodeError::UnknownOpcode(opcode)),
        };
        if !r.remaining().is_empty() {
            return Err(DecodeError::TrailingBytes { opcode });
        }
        Ok(c)
    }

    /// Value, count and id-range rules. The writer checks them (with [`Limits::ANY`]) before
    /// writing, the reader after decoding.
    pub fn validate(&self, lim: &Limits) -> Result<(), DecodeError> {
        let opcode = self.opcode();
        let bad = |field: &'static str| DecodeError::BadValue { opcode, field };
        let check = |ok: bool, field: &'static str| if ok { Ok(()) } else { Err(bad(field)) };
        let id = |v: u32, field: &'static str| check(v <= lim.max_id, field);
        let some_id = |v: u32, field: &'static str| check(v != 0 && v <= lim.max_id, field);
        let at_most = |field: &'static str, count: usize, max: u32| {
            if count > max as usize {
                Err(DecodeError::TooMany {
                    opcode,
                    field,
                    count: u32::try_from(count).unwrap_or(u32::MAX),
                })
            } else {
                Ok(())
            }
        };
        match *self {
            Cmd12::SetPso { pso } => id(pso, "pso"),
            Cmd12::SetRootSig { sig, .. } => id(sig, "root signature"),
            Cmd12::RootConsts {
                param,
                first,
                values,
                ..
            } => {
                check(param < limits::ROOT_DWORDS, "root parameter")?;
                at_most("root constants", values.len(), limits::ROOT_DWORDS)?;
                let n = values.len() as u32;
                check(
                    n > 0 && first <= limits::ROOT_DWORDS - n,
                    "root constant range",
                )
            }
            Cmd12::RootView { param, .. } => check(param < limits::ROOT_DWORDS, "root parameter"),
            Cmd12::RootTable {
                param, heap, index, ..
            } => {
                check(param < limits::ROOT_DWORDS, "root parameter")?;
                some_id(heap, "descriptor heap")?;
                check(index < limits::HEAP_INDEX, "descriptor index")
            }
            Cmd12::SetHeaps { res, smp } => {
                id(res, "resource heap")?;
                id(smp, "sampler heap")
            }
            Cmd12::Topology(t) => check(t <= limits::TOPOLOGY, "topology"),
            Cmd12::VertexBuffers { first, views } => {
                at_most("vertex buffers", views.len(), limits::VERTEX_BUFFERS)?;
                check(
                    first <= limits::VERTEX_BUFFERS - views.len() as u32,
                    "vertex buffer slots",
                )
            }
            Cmd12::IndexBuffer { va, format, .. } => check(
                format == FORMAT_R16_UINT || format == FORMAT_R32_UINT || (format == 0 && va == 0),
                "index format",
            ),
            Cmd12::Viewports(v) => at_most("viewports", v.len(), limits::VIEWPORTS),
            Cmd12::Scissors(v) => at_most("scissors", v.len(), limits::VIEWPORTS),
            Cmd12::BlendFactor(_)
            | Cmd12::StencilRef(_)
            | Cmd12::DepthBounds { .. }
            | Cmd12::EndPass
            | Cmd12::Draw { .. }
            | Cmd12::DrawIndexed { .. } => Ok(()),
            Cmd12::Targets { rtvs, dsv, flags } => {
                at_most("render targets", rtvs.len(), limits::RENDER_TARGETS)?;
                for v in rtvs.iter() {
                    id(v, "render target view")?;
                }
                id(dsv, "depth view")?;
                check(flags <= 3, "target flags")
            }
            Cmd12::ClearRtv { view, rects, .. } | Cmd12::ClearUav { view, rects, .. } => {
                some_id(view, "view")?;
                at_most("rects", rects.len(), limits::CLEAR_RECTS)
            }
            Cmd12::ClearDsv {
                view,
                flags,
                stencil,
                rects,
                ..
            } => {
                some_id(view, "view")?;
                check((1..=3).contains(&flags), "clear flags")?;
                check(stencil <= 0xff, "stencil")?;
                at_most("rects", rects.len(), limits::CLEAR_RECTS)
            }
            Cmd12::DiscardResource {
                resource,
                first,
                count,
            } => {
                some_id(resource, "resource")?;
                check(
                    count == ALL || first.checked_add(count).is_some(),
                    "subresource range",
                )
            }
            Cmd12::DiscardView { view } => some_id(view, "view"),
            Cmd12::BeginPass { flags } => check(flags <= 0x1f, "pass flags"),
            Cmd12::Dispatch { x, y, z } => check(
                x <= limits::GROUPS && y <= limits::GROUPS && z <= limits::GROUPS,
                "thread groups",
            ),
            Cmd12::DispatchMesh { x, y, z } => check(
                x <= limits::GROUPS
                    && y <= limits::GROUPS
                    && z <= limits::GROUPS
                    && u64::from(x) * u64::from(y) * u64::from(z) <= limits::MESH_GRID,
                "thread groups",
            ),
            Cmd12::ExecuteIndirect {
                args, count, sig, ..
            } => {
                some_id(args, "argument buffer")?;
                id(count, "count buffer")?;
                at_most("indirect args", sig.len(), limits::INDIRECT_ARGS)?;
                check(!sig.is_empty(), "indirect args")?;
                for a in sig.iter() {
                    check(a.kind <= limits::INDIRECT_ARG_TYPE, "indirect arg type")?;
                }
                Ok(())
            }
            Cmd12::Barriers(b) => {
                at_most("barriers", b.len(), limits::BARRIERS)?;
                for b in b.iter() {
                    check(b.kind <= barrier::UAV && b.flags <= 3, "barrier")?;
                    id(b.resource, "barrier resource")?;
                    id(b.after_resource, "barrier resource")?;
                }
                Ok(())
            }
            Cmd12::Barriers12(b) => {
                at_most("barriers", b.len(), limits::BARRIERS)?;
                for b in b.iter() {
                    check(b.kind <= barrier12::BUFFER, "barrier12 kind")?;
                    id(b.resource, "barrier resource")?;
                }
                Ok(())
            }
            Cmd12::CopyBuffer { dst, src, .. }
            | Cmd12::CopyResource { dst, src }
            | Cmd12::Resolve { dst, src, .. } => {
                some_id(dst, "destination")?;
                some_id(src, "source")
            }
            Cmd12::CopyTexture { dst, src, .. } => {
                check(dst.kind <= 1 && src.kind <= 1, "copy location kind")?;
                some_id(dst.resource, "destination")?;
                some_id(src.resource, "source")
            }
            Cmd12::BeginQuery { heap, kind, .. } | Cmd12::EndQuery { heap, kind, .. } => {
                some_id(heap, "query heap")?;
                check(kind <= limits::QUERY_TYPE, "query type")
            }
            Cmd12::ResolveQuery {
                heap,
                kind,
                first,
                count,
                dst,
                ..
            } => {
                some_id(heap, "query heap")?;
                some_id(dst, "destination")?;
                check(kind <= limits::QUERY_TYPE, "query type")?;
                check(first.checked_add(count).is_some(), "query range")
            }
            Cmd12::Predicate { buffer, op, .. } => {
                id(buffer, "predicate buffer")?;
                check(op <= 1, "predication op")
            }
        }
    }
}

/// Appends Cmd12 records to a caller-supplied sink (the allocator arena, or a `Vec<u8>`).
pub struct Writer<'s, S: Sink> {
    sink: &'s mut S,
    records: u32,
    bytes: u64,
}

impl<'s, S: Sink> Writer<'s, S> {
    pub fn new(sink: &'s mut S) -> Self {
        Writer {
            sink,
            records: 0,
            bytes: 0,
        }
    }

    /// Validates `c` (format rules, any id) and appends it; returns the record's length in
    /// bytes. Nothing is written on an error.
    pub fn push(&mut self, c: &Cmd12<'_>) -> Result<usize, EncodeError> {
        c.validate(&Limits::ANY).map_err(EncodeError::Invalid)?;
        let len = c.encoded_len();
        if len > MAX_RECORD {
            return Err(EncodeError::TooLarge {
                opcode: c.opcode(),
                len,
            });
        }
        debug_assert_eq!(len % 4, 0);
        self.sink.put(&c.opcode().to_le_bytes());
        self.sink.put(&((len / 4) as u16).to_le_bytes());
        c.encode_payload(self.sink);
        self.records += 1;
        self.bytes += len as u64;
        Ok(len)
    }

    /// Records written so far.
    pub fn records(&self) -> u32 {
        self.records
    }

    /// Bytes written so far.
    pub fn bytes(&self) -> u64 {
        self.bytes
    }
}

/// Encodes one record into a new `Vec` (tests, seeds).
pub fn encode_one(c: &Cmd12<'_>) -> Result<Vec<u8>, EncodeError> {
    let mut v = Vec::new();
    Writer::new(&mut v).push(c)?;
    Ok(v)
}

/// Validating reader over one byte range of Cmd12 records.
pub struct Reader12<'b> {
    base: *const u8,
    len: usize,
    pos: usize,
    lim: Limits,
    scratch: Vec<u8>,
    records: u32,
    failed: bool,
    _bytes: PhantomData<&'b [u8]>,
}

// SAFETY: the reader only copies out of the range it was given (a shared slice, or memory the
// caller of `from_raw` vouched for during 'b); it holds no thread-affine state.
unsafe impl Send for Reader12<'_> {}

impl<'b> Reader12<'b> {
    pub fn new(bytes: &'b [u8], lim: Limits) -> Self {
        // SAFETY: a slice is readable for its whole length during 'b.
        unsafe { Self::from_raw(bytes.as_ptr(), bytes.len(), lim) }
    }

    /// A reader over memory another party may write concurrently (the producer's arena): each
    /// record is copied once and only the copy is decoded, so a concurrent write can only turn
    /// into a rejected record or a different, still validated, one.
    ///
    /// # Safety
    /// `base..base + len` must lie within one allocation and stay mapped and readable for 'b.
    pub unsafe fn from_raw(base: *const u8, len: usize, lim: Limits) -> Self {
        Reader12 {
            base,
            len,
            pos: 0,
            lim,
            scratch: Vec::new(),
            records: 0,
            failed: false,
            _bytes: PhantomData,
        }
    }

    /// Records decoded so far.
    pub fn records(&self) -> u32 {
        self.records
    }

    /// True once every byte was read without an error.
    pub fn done(&self) -> bool {
        !self.failed && self.pos == self.len
    }

    /// The next record; `None` at the end of the range or after an error (the first error is
    /// returned once).
    #[allow(
        clippy::should_implement_trait,
        reason = "a lending iterator: each record borrows the reader's private copy"
    )]
    pub fn next(&mut self) -> Option<Result<Cmd12<'_>, Error12>> {
        if self.failed || self.pos == self.len {
            return None;
        }
        let pos = self.pos;
        let offset = u32::try_from(pos).unwrap_or(u32::MAX);
        let left = self.len - pos;
        let fail = |err| Some(Err(Error12 { offset, err }));
        if left < HEADER {
            self.failed = true;
            return fail(DecodeError::Truncated { opcode: 0 });
        }
        let mut h = [0u8; HEADER];
        // SAFETY: pos + HEADER <= len, inside the range the constructor's caller vouched for.
        unsafe { ptr::copy_nonoverlapping(self.base.add(pos), h.as_mut_ptr(), HEADER) };
        let opcode = u16::from_le_bytes([h[0], h[1]]);
        let len = usize::from(u16::from_le_bytes([h[2], h[3]])) * 4;
        if len == 0 || len > left {
            self.failed = true;
            return fail(if len == 0 {
                DecodeError::BadValue {
                    opcode,
                    field: "record length",
                }
            } else {
                DecodeError::Truncated { opcode }
            });
        }
        let body = len - HEADER;
        self.scratch.clear();
        self.scratch.resize(body, 0);
        // SAFETY: pos + len <= len of the range; scratch holds body bytes.
        unsafe {
            ptr::copy_nonoverlapping(self.base.add(pos + HEADER), self.scratch.as_mut_ptr(), body)
        };
        self.pos = pos + len;
        let lim = self.lim;
        match Cmd12::decode(opcode, &self.scratch).and_then(|c| c.validate(&lim).map(|()| c)) {
            Ok(c) => {
                self.records += 1;
                Some(Ok(c))
            }
            Err(err) => {
                self.failed = true;
                fail(err)
            }
        }
    }
}

/// The fuzz body shared by the cargo-fuzz target (`fuzz/fuzz_targets/cmd12.rs`), the wine-hosted
/// i686 driver (`tests/fuzz32.rs`) and the crate tests: the first 4 bytes are the reader's
/// `max_id`, the rest a Cmd12 range. Every accepted record must pass the writer's checks and
/// re-encode to a record that decodes and re-encodes to the same bytes.
#[doc(hidden)]
pub fn fuzz_stream(data: &[u8]) {
    let Some((head, body)) = data.split_first_chunk::<4>() else {
        return;
    };
    let lim = Limits {
        max_id: u32::from_le_bytes(*head),
    };
    let mut r = Reader12::new(body, lim);
    let mut n = 0u32;
    while let Some(rec) = r.next() {
        let Ok(c) = rec else {
            break;
        };
        n += 1;
        let once = encode_one(&c).expect("a decoded record passes the writer");
        let mut again = Reader12::new(&once, lim);
        let c2 = again
            .next()
            .expect("one record")
            .expect("a re-encoded record decodes");
        let twice = encode_one(&c2).expect("and re-encodes");
        assert_eq!(once, twice, "re-encoding is stable");
        assert!(again.next().is_none() && again.done());
    }
    assert_eq!(r.records(), n);
}

#[cfg(test)]
mod tests;

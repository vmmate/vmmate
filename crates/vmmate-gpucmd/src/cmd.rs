//! The command set: the D3D11 subset M2 needs, in the pass/state model of vmmate-metal.
//! Protocol 1.0 is [`Cmd`]; protocol 1.1 adds [`Ext`] (1D/3D textures, copies, resolve,
//! mip generation, readback), 1.2 the `PresentRegion` hint, 1.3 compute shaders,
//! dispatches and unordered access views; [`Any`] is either. Object ids are `u32` handles the producer allocates (0 = none,
//! one namespace for all objects). Pipelines are never created explicitly: the consumer
//! hashes the `SetState` key (+ pass formats) into its pipeline cache, and translates DXBC
//! into MSL with a cache by DXBC hash.
//!
//! Record = 8-byte header (`u32 len` incl. header, `u16 opcode`, `u16 flags` = 0), then the
//! payload: fields little-endian, unaligned, in declaration order. Variable parts carry
//! explicit lengths/counts (`Data`, `List`); the decoder rejects trailing bytes.
//!
//! Why two enums: a 1.0 consumer matches `Cmd` exhaustively. Keeping the 1.1 commands in
//! their own enum lets it keep compiling unchanged, and at run time it still sees them
//! through [`Cmd::decode`] / `Consumer::next_cmd` as `UnknownOpcode` (reported, skipped),
//! like any unknown opcode. A 1.1 consumer decodes with [`Any::decode`] /
//! `Consumer::next_any`. The producer pushes either enum (both implement [`Command`]).

use crate::wire::{
    DecodeError, Item, List, Reader, Sink, exact_payload, le_f32, le_i32, le_u32, le_u64,
};

/// Record header size in bytes.
pub const RECORD_HEADER: usize = 8;

/// Opcodes. Never renumber; new commands get new numbers (and bump the minor version).
/// The first minor version whose consumer runs D3D12 stream output: `Ext::SetStreamOutputTargets12`,
/// `Ext::StreamOutputQuery` and `Ext::ResolveStreamOutputQueries`.
pub const MINOR_SO12: u16 = 27;

pub mod op {
    pub const CREATE_BUFFER: u16 = 0x01;
    pub const CREATE_TEXTURE2D: u16 = 0x02;
    pub const CREATE_VIEW: u16 = 0x03;
    pub const CREATE_SHADER: u16 = 0x04;
    pub const CREATE_INPUT_LAYOUT: u16 = 0x05;
    pub const CREATE_BLEND_STATE: u16 = 0x06;
    pub const CREATE_RASTERIZER_STATE: u16 = 0x07;
    pub const CREATE_DEPTH_STENCIL_STATE: u16 = 0x08;
    pub const CREATE_SAMPLER: u16 = 0x09;
    pub const DESTROY: u16 = 0x0A;
    pub const UPDATE_SUBRESOURCE: u16 = 0x0B;
    /// 1.1 ([`super::Ext`]).
    pub const CREATE_TEXTURE1D: u16 = 0x0C;
    /// 1.1 ([`super::Ext`]).
    pub const CREATE_TEXTURE3D: u16 = 0x0D;
    pub const BEGIN_PASS: u16 = 0x20;
    pub const END_PASS: u16 = 0x21;
    pub const SET_STATE: u16 = 0x22;
    pub const SET_DYNAMIC: u16 = 0x23;
    pub const SET_VERTEX_BUFFERS: u16 = 0x24;
    pub const SET_INDEX_BUFFER: u16 = 0x25;
    pub const SET_CONSTANT_BUFFER: u16 = 0x26;
    pub const SET_CONSTANT_BYTES: u16 = 0x27;
    pub const SET_SHADER_RESOURCES: u16 = 0x28;
    pub const SET_SAMPLERS: u16 = 0x29;
    pub const SET_VIEWPORTS: u16 = 0x2A;
    pub const SET_SCISSORS: u16 = 0x2B;
    pub const CLEAR_RTV: u16 = 0x40;
    pub const CLEAR_DSV: u16 = 0x41;
    pub const DRAW: u16 = 0x42;
    pub const DRAW_INDEXED: u16 = 0x43;
    /// Transfers (1.1, [`super::Ext`]); always outside passes.
    pub const COPY_RESOURCE: u16 = 0x50;
    pub const COPY_SUBRESOURCE_REGION: u16 = 0x51;
    pub const RESOLVE_SUBRESOURCE: u16 = 0x52;
    pub const GENERATE_MIPS: u16 = 0x53;
    pub const READBACK: u16 = 0x54;
    pub const PRESENT: u16 = 0x60;
    pub const FENCE: u16 = 0x61;
    /// 1.2 ([`super::Ext`]): changed region of the next Present.
    pub const PRESENT_REGION: u16 = 0x62;
    /// 1.28 ([`super::Ext::GammaRamp`]).
    pub const GAMMA_RAMP: u16 = 0x33;
    /// [`crate::hdr::MINOR`] ([`super::Ext::HdrOutput`]; PLACEHOLDER).
    pub const HDR_OUTPUT: u16 = 0x35;
    /// Compute and unordered access views (1.3, [`super::Ext`]).
    pub const CREATE_UAV: u16 = 0x0E;
    pub const SET_COMPUTE_SHADER: u16 = 0x2C;
    pub const SET_UAVS: u16 = 0x2D;
    pub const DISPATCH: u16 = 0x44;
    pub const DISPATCH_INDIRECT: u16 = 0x45;
    /// [`super::Ext::DispatchMesh`] (protocol `crate::MINOR_MESH`).
    pub const DISPATCH_MESH: u16 = 0x4A;
    pub const CLEAR_UAV: u16 = 0x46;
    pub const COPY_STRUCTURE_COUNT: u16 = 0x55;
    /// 1.4 ([`super::Ext`]): a buffer's contents now live in producer memory.
    pub const BUFFER_MEMORY: u16 = 0x0F;
    /// 1.5 ([`super::Ext`]): a readback into producer memory, written by the GPU.
    pub const READBACK_MEMORY: u16 = 0x56;
    /// Geometry shaders ([`super::Ext::SetGeometryShader`], protocol 1.6).
    pub const SET_GEOMETRY_SHADER: u16 = 0x2E;
    /// Stream output ([`super::Ext::CreateStreamOutput`],
    /// [`super::Ext::SetStreamOutputTargets`], protocol 1.7).
    pub const CREATE_STREAM_OUTPUT: u16 = 0x10;
    pub const SET_SO_TARGETS: u16 = 0x2F;
    pub const DRAW_AUTO: u16 = 0x47;
    /// 1.8 ([`super::Ext::ReadStreamOutputStatistics`]).
    pub const READ_SO_STATISTICS: u16 = 0x57;
    /// D3D12 stream output (protocol `crate::cmd::MINOR_SO12`): [`super::Ext::SetStreamOutputTargets12`],
    /// [`super::Ext::StreamOutputQuery`], [`super::Ext::ResolveStreamOutputQueries`].
    pub const SET_SO_TARGETS12: u16 = 0x59;
    pub const SO_QUERY: u16 = 0x5A;
    pub const RESOLVE_SO_QUERIES: u16 = 0x5B;
    /// 1.9 ([`super::Ext::ImportSurface`]).
    pub const IMPORT_SURFACE: u16 = 0x11;
    /// 1.10 ([`super::Ext::PrewarmPipeline`], [`super::Ext::PrewarmCompute`]).
    pub const PREWARM_PIPELINE: u16 = 0x12;
    pub const PREWARM_COMPUTE: u16 = 0x13;
    /// 1.11 ([`super::Ext::ViewSwizzle`]).
    pub const VIEW_SWIZZLE: u16 = 0x14;
    /// 1.12 ([`super::Ext::CreateHeap`], [`super::Ext::Place`]).
    pub const CREATE_HEAP: u16 = 0x15;
    pub const PLACE: u16 = 0x16;
    /// 1.15 ([`super::Ext::Discard`]).
    pub const DISCARD: u16 = 0x17;
    /// 1.16 ([`super::Ext::CopyBufferToTexture`]).
    pub const COPY_BUFFER_TO_TEXTURE: u16 = 0x58;
    /// 1.17 ([`super::Ext::ResolveHint`]).
    pub const RESOLVE_HINT: u16 = 0x18;
    /// 1.31 ([`super::Ext::DepthBounds`]): only to a consumer whose hello sets
    /// `ring::hello_flags::DEPTH_BOUNDS`.
    pub const DEPTH_BOUNDS: u16 = 0x31;
    /// 1.38 ([`super::Ext::VertexBufferSizes`]):
    /// only to a consumer of minor [`super::MINOR_VB_SIZES`] or later.
    pub const VERTEX_BUFFER_SIZES: u16 = 0x5E;
    /// 1.18 ([`super::Ext::UavCounter`]).
    pub const UAV_COUNTER: u16 = 0x19;
    /// 1.19 ([`super::Ext::DescriptorHeap`], [`super::Ext::HeapWrite`]).
    pub const DESCRIPTOR_HEAP: u16 = 0x1a;
    pub const HEAP_WRITE: u16 = 0x1b;
    /// 1.19 ([`super::Ext::HeapTables`]).
    pub const HEAP_TABLES: u16 = 0x1c;
    /// 1.31: reserved textures ([`super::Ext::TilePool`], [`super::Ext::ReserveTexture`],
    /// [`super::Ext::TileMappings`]; minor [`crate::tiles::MINOR`], hello `PLACEMENT_SPARSE`).
    pub const TILE_POOL: u16 = 0x34;
    pub const RESERVE_TEXTURE: u16 = 0x32;
    pub const TILE_MAPPINGS: u16 = 0x5C;
    /// 1.20 ([`super::Ext::SetTessShaders`]).
    pub const SET_TESS_SHADERS: u16 = 0x1d;
    /// 1.22 ([`super::Ext::Upscale`]).
    pub const UPSCALE: u16 = 0x1e;
    /// 1.22 ([`super::Ext::ShareTexture`], [`super::Ext::OpenSharedTexture`]).
    pub const SHARE_TEXTURE: u16 = 0x1f;
    pub const OPEN_SHARED_TEXTURE: u16 = 0x30;
    /// 1.26 ([`super::Ext::Timestamp`]; [`crate::MINOR_TIMESTAMPS`]).
    pub const TIMESTAMP: u16 = 0x3A;
    /// 1.29 ([`super::Ext::Occlusion`], `crate::MINOR_OCCLUSION`).
    pub const OCCLUSION: u16 = 0x4B;
    /// 1.24 ([`super::Ext::DrawIndirect`], [`super::Ext::DrawIndexedIndirect`]).
    pub const DRAW_INDIRECT: u16 = 0x48;
    pub const DRAW_INDEXED_INDIRECT: u16 = 0x49;
    /// 1.33 ([`super::Ext::IndirectCount`]; [`crate::MINOR_INDIRECT_COUNT`]).
    pub const INDIRECT_COUNT: u16 = 0x4C;
    /// 1.34 ([`super::Ext::BufferVa`], [`super::Ext::IndirectCall`],
    /// [`super::Ext::IndirectCallEnd`]; [`crate::MINOR_INDIRECT_CALL`]).
    pub const BUFFER_VA: u16 = 0x4D;
    pub const INDIRECT_CALL: u16 = 0x4E;
    pub const INDIRECT_CALL_END: u16 = 0x4F;
    /// 1.36 ([`super::Ext::ShaderReplay`]; [`crate::shaderpack::MINOR`]).
    pub const SHADER_REPLAY: u16 = 0x5D;
    /// Async compute lanes ([`super::Ext::QueueLane`], [`super::Ext::LaneSignal`],
    /// [`super::Ext::LaneWait`]; `crate::asyncq::MINOR`): only to a consumer
    /// whose hello sets `ring::hello_flags::ASYNC_COMPUTE`.
    pub const QUEUE_LANE: u16 = 0x36;
    pub const LANE_SIGNAL: u16 = 0x37;
    pub const LANE_WAIT: u16 = 0x38;
    /// 1.39, D3D12 command lists on Metal 4 ([`super::Ext::ListClosed`], [`super::Ext::Execute12`],
    /// [`super::Ext::AllocReset`], [`super::Ext::RootSig12`], [`super::Ext::Pso12`],
    /// [`super::Ext::Va12`]; [`crate::MINOR_D3D12_MTL4`]): only to a consumer whose hello
    /// sets `ring::hello_flags::D3D12_MTL4`.
    pub const LIST_CLOSED: u16 = 0x63;
    pub const EXECUTE12: u16 = 0x64;
    pub const ALLOC_RESET: u16 = 0x65;
    pub const ROOT_SIG12: u16 = 0x66;
    pub const PSO12: u16 = 0x67;
    pub const VA12: u16 = 0x68;
    /// 1.40 ([`super::Ext::PersistPass`], [`crate::MINOR_PERSIST_PASS`]): switch
    /// persistent pass bindings on or off (always outside a pass; resets graphics bindings).
    pub const PERSIST_PASS: u16 = 0x69;
    /// 1.41 ([`super::Ext::CbSlab`], [`crate::MINOR_CB_RANGE_SIZE`]): mark a buffer as
    /// a sub-allocated dynamic constant-buffer slab so `Cmd::SetConstantBuffer { size }` acts as
    /// a strict readable upper bound (reads past `offset + size` return zero).
    pub const CB_SLAB: u16 = 0x6a;
}

/// D3D11 limits enforced by the decoder.
pub mod limits {
    pub const RENDER_TARGETS: u32 = 8;
    pub const VERTEX_BUFFERS: u32 = 16; // Metal slots 0..16 (cbuffers live at 16+n)
    pub const CONSTANT_BUFFERS: u32 = 14;
    pub const SHADER_RESOURCES: u32 = 128;
    pub const SAMPLERS: u32 = 16;
    pub const VIEWPORTS: u32 = 16;
    pub const INPUT_ELEMENTS: u32 = 32;
    pub const SEMANTIC_NAME: u32 = 64;
    pub const INLINE_CONSTANTS: u32 = 4096;
    /// UAV slots per stage on the wire (protocol 1.14): 0-15 are UAV registers u0-u15 (raw
    /// or typed, as the shader declares them); 16-31 are typed UAVs only, which a D3D12
    /// compact layout numbers apart from the raw ones (`TYPED_UAV_BASE`), so a stage binds
    /// 16 raw and 16 typed UAVs. A producer sends slots 16-31 only to a 1.14 consumer, 8-15
    /// only to a 1.13 one.
    pub const UAVS: u32 = 32;
    /// UAV registers a shader binds (D3D11.0 has 8; 16 since protocol 1.13, for D3D12 compute
    /// and D3D11.1): the D3D11 API's UAV slots, and the slots of a 1.13 consumer.
    pub const REGISTER_UAVS: u32 = 16;
    /// UAV slots of a consumer before protocol 1.13.
    pub const UAVS_1_12: u32 = 8;
    /// The first slot of the separately numbered typed UAVs (slot `TYPED_UAV_BASE + k` binds
    /// at the same Metal texture slot as register u`k`).
    pub const TYPED_UAV_BASE: u32 = 16;
    /// D3D11_CS_DISPATCH_MAX_THREAD_GROUPS_PER_DIMENSION.
    pub const DISPATCH_GROUPS: u32 = 65535;
    /// D3D12_MS_DISPATCH_MAX_THREAD_GROUPS_PER_DIMENSION and ..._PER_GRID: a DispatchMesh grid.
    pub const MESH_GROUPS: u32 = 65535;
    pub const MESH_GRID: u64 = 1 << 22;
    /// Stream-output declaration entries (D3D11_SO_STREAM_COUNT *
    /// D3D11_SO_OUTPUT_COMPONENT_COUNT).
    pub const SO_ENTRIES: u32 = 512;
    /// Queries one [`super::Ext::ResolveStreamOutputQueries`] resolves (a D3D12 query heap's
    /// most, as the front allows).
    pub const SO_QUERIES: u32 = 1 << 16;
    /// Bytes per vertex in a stream-output target (D3D11_SO_BUFFER_MAX_STRIDE_IN_BYTES; D3D12's too).
    pub const SO_STRIDE: u32 = 2048;
    /// Descriptors in a shader-visible CBV/SRV/UAV heap (D3D12 resource binding tier 2/3).
    pub const HEAP_DESCRIPTORS: u32 = 1_000_000;
    /// Descriptors in a shader-visible sampler heap (D3D12_MAX_SHADER_VISIBLE_SAMPLER_HEAP_SIZE).
    pub const SAMPLER_HEAP_DESCRIPTORS: u32 = 4096;
    /// Records in one [`super::Ext::HeapWrite`].
    pub const HEAP_WRITE_RECORDS: u32 = 4096;
    /// Heap tables one stage reads ([`super::Ext::HeapTables`]; slotmap::HEAP_TABLE + t).
    pub const HEAP_TABLES: u32 = 64;
    /// Runs in one [`super::Ext::TileMappings`] (24 bytes each).
    pub const TILE_RUNS: u32 = 2048;
    /// D3D12 tile edges a [`super::Ext::ReserveTexture`] may name (texels; powers of two).
    pub const TILE_EDGE: u32 = 512;
    /// Bytes of one [`super::Ext::ListClosed`] range (one arena page).
    pub const ARENA_RANGE_BYTES: u32 = 64 * 1024;
    /// Arena ranges of one [`super::Ext::ListClosed`] (64 KiB pages: 256 MiB of commands).
    pub const ARENA_RANGES: u32 = 4096;
    /// Lists in one [`super::Ext::Execute12`] (the producer splits longer ExecuteCommandLists).
    pub const EXECUTE_LISTS: u32 = 4096;
    /// Parameters of a [`super::Ext::RootSig12`] (D3D12: 64 dwords).
    pub const ROOT_PARAMS: u32 = 64;
    /// Descriptor ranges of all tables of a [`super::Ext::RootSig12`].
    pub const ROOT_RANGES: u32 = 4096;
    /// Static samplers of a root signature (D3D12_MAX_ROOT_COST allows 2032).
    pub const STATIC_SAMPLERS: u32 = 2032;
    /// Bytes of a root record (64 parameters in 8-byte slots).
    pub const ROOT_RECORD: u32 = 512;
}

/// Bytes attached to a command: none, inline in the record, or a range of the shared
/// upload heap (validated against the heap by [`Data::resolve`] on the consumer side).
/// Wire: `u32 kind` (0 none, 1 inline: `u32 len` + bytes, 2 heap: `u64 offset`, `u64 len`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Data<'a> {
    #[default]
    None,
    Inline(&'a [u8]),
    Heap {
        offset: u64,
        len: u64,
    },
}

impl<'a> Data<'a> {
    fn encode<S: Sink>(&self, s: &mut S) {
        match *self {
            Data::None => s.u32(0),
            Data::Inline(b) => {
                s.u32(1);
                s.u32(b.len() as u32);
                s.put(b);
            }
            Data::Heap { offset, len } => {
                s.u32(2);
                s.u64(offset);
                s.u64(len);
            }
        }
    }
    fn decode(r: &mut Reader<'a>) -> Result<Self, DecodeError> {
        match r.u32()? {
            0 => Ok(Data::None),
            1 => {
                let n = r.u32()? as usize;
                Ok(Data::Inline(r.take(n)?))
            }
            2 => Ok(Data::Heap {
                offset: r.u64()?,
                len: r.u64()?,
            }),
            _ => Err(r.bad("data kind")),
        }
    }
    /// The validated heap range of a `Heap` payload (`None` for other kinds or out of range):
    /// what the executor's zero-copy path blits from (`upload`).
    pub fn heap_ref(&self, heap_len: usize) -> Option<crate::upload::HeapRef> {
        match *self {
            Data::Heap { offset, len } => crate::upload::heap_ref(offset, len, heap_len),
            _ => None,
        }
    }
    /// The bytes, with heap ranges bounds-checked against `heap` (`None` if out of range).
    pub fn resolve<'h>(&self, heap: &'h [u8]) -> Option<&'h [u8]>
    where
        'a: 'h,
    {
        match *self {
            Data::None => Some(&[]),
            Data::Inline(b) => Some(b),
            Data::Heap { offset, len } => {
                heap.get(crate::upload::heap_ref(offset, len, heap.len())?.range())
            }
        }
    }
}

macro_rules! wire_enum {
    ($(#[$m:meta])* $name:ident, $field:literal { $($v:ident = $n:literal),* $(,)? }) => {
        $(#[$m])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        #[repr(u32)]
        pub enum $name { $($v = $n),* }
        impl $name {
            #[inline(always)]
            fn from_u32(v: u32, opcode: u16) -> Result<Self, DecodeError> {
                match v {
                    $($n => Ok($name::$v),)*
                    _ => Err(DecodeError::BadValue { opcode, field: $field }),
                }
            }
            #[inline]
            fn decode(r: &mut Reader<'_>) -> Result<Self, DecodeError> {
                Self::from_u32(r.u32()?, r.opcode())
            }
        }
    };
}

wire_enum!(
    /// Shader stage (also selects the binding table for per-stage bindings).
    /// `Amplification` and `Mesh` (protocol `crate::MINOR_MESH`) name a D3D12 mesh pipeline's
    /// shaders in `CreateShader` only: their bindings ride the geometry and vertex tables
    /// ([`Ext::DispatchMesh`]), so every binding command refuses them.
    ShaderStage, "shader stage" { Vertex = 0, Pixel = 1, Geometry = 2, Hull = 3, Domain = 4, Compute = 5, Amplification = 6, Mesh = 7 }
);

impl ShaderStage {
    #[inline(always)]
    fn from_bound_u32(v: u32, opcode: u16) -> Result<Self, DecodeError> {
        match ShaderStage::from_u32(v, opcode)? {
            ShaderStage::Amplification | ShaderStage::Mesh => Err(DecodeError::BadValue {
                opcode,
                field: "bound shader stage",
            }),
            s => Ok(s),
        }
    }
    /// A stage of a binding command: one with a binding table (never `Amplification` or
    /// `Mesh`).
    #[inline]
    fn decode_bound(r: &mut Reader<'_>) -> Result<Self, DecodeError> {
        Self::from_bound_u32(r.u32()?, r.opcode())
    }
}
wire_enum!(
    /// Which kind of view a `CreateView` makes.
    ViewKind, "view kind" { RenderTarget = 0, DepthStencil = 1, ShaderResource = 2 }
);
wire_enum!(
    /// Attachment load action at `BeginPass` (Metal `MTLLoadAction`).
    LoadAction, "load action" { Load = 0, Clear = 1, DontCare = 2 }
);

/// Fixed-layout structs: every field a scalar (`u8`/`bool`/`u32`/`i32`/`f32`/`u64`) or an
/// array of them, encoded in order.
///
/// The default arm requires every field to implement [`UnvalidatedScalar`] (compile error if a
/// `bool` or validated nested struct is added), generating a single bounds check (`take_array`)
/// and setting [`Item::FIXED_UNVALIDATED_LEN`]. Structs carrying validated fields (`bool`,
/// `RtBlend`, etc.) must use `wire_struct!(validated ...)` so sequential validation runs.
macro_rules! wire_struct {
    (validated $(#[$m:meta])* $name:ident { $($f:ident : $t:ty),* $(,)? }) => {
        $(#[$m])*
        #[derive(Clone, Copy, Debug, PartialEq, Default)]
        pub struct $name { $(pub $f: $t),* }
        impl<'a> Item<'a> for $name {
            #[inline]
            fn encode<S: Sink>(&self, s: &mut S) { $(Scalar::put(&self.$f, s);)* }
            #[inline]
            fn decode(r: &mut Reader<'a>) -> Result<Self, DecodeError> {
                Ok($name { $($f: Scalar::get(r, stringify!($f))?),* })
            }
        }
    };
    ($(#[$m:meta])* $name:ident { $($f:ident : $t:ty),* $(,)? }) => {
        $(#[$m])*
        #[derive(Clone, Copy, Debug, PartialEq, Default)]
        pub struct $name { $(pub $f: $t),* }
        impl $name {
            #[inline(always)]
            fn from_wire_array(b: &[u8; <Self as UnvalidatedScalar>::WIRE_SIZE]) -> Self {
                <Self as UnvalidatedScalar>::from_wire_bytes(b)
            }
        }
        impl Scalar for $name {
            #[inline]
            fn put<S: Sink>(&self, s: &mut S) { Item::encode(self, s) }
            #[inline]
            fn get(r: &mut Reader<'_>, _: &'static str) -> Result<Self, DecodeError> {
                <$name as Item>::decode(r)
            }
        }
        impl UnvalidatedScalar for $name {
            const WIRE_SIZE: usize = 0 $(+ <$t as UnvalidatedScalar>::WIRE_SIZE)*;
            #[inline(always)]
            fn from_wire_bytes(b: &[u8]) -> Self {
                debug_assert!(b.len() >= Self::WIRE_SIZE);
                let mut off = 0usize;
                $(
                    let $f = <$t as UnvalidatedScalar>::from_wire_bytes(&b[off..]);
                    off += <$t as UnvalidatedScalar>::WIRE_SIZE;
                )*
                let _ = off;
                $name { $($f),* }
            }
        }
        impl<'a> Item<'a> for $name {
            const FIXED_UNVALIDATED_LEN: Option<usize> = Some(<Self as UnvalidatedScalar>::WIRE_SIZE);
            #[inline]
            fn encode<S: Sink>(&self, s: &mut S) { $(Scalar::put(&self.$f, s);)* }
            #[inline]
            fn decode(r: &mut Reader<'a>) -> Result<Self, DecodeError> {
                Ok(Self::from_wire_array(
                    r.take_array::<{ <Self as UnvalidatedScalar>::WIRE_SIZE }>()?,
                ))
            }
        }
    };
}

/// Scalar and fixed-array fields of [`wire_struct`]s.
trait Scalar: Sized {
    fn put<S: Sink>(&self, s: &mut S);
    fn get(r: &mut Reader<'_>, field: &'static str) -> Result<Self, DecodeError>;
}

/// A [`Scalar`] whose wire representation has a fixed byte size and performs zero value
/// validation (every bit pattern of length `WIRE_SIZE` is valid).
/// Intentionally NOT implemented for `bool` or validated nested structs (`RtBlend`).
trait UnvalidatedScalar: Scalar {
    const WIRE_SIZE: usize;
    /// Caller must pass a slice of length `>= Self::WIRE_SIZE`.
    fn from_wire_bytes(b: &[u8]) -> Self;
}

macro_rules! scalar {
    ($t:ty, $m:ident) => {
        impl Scalar for $t {
            #[inline]
            fn put<S: Sink>(&self, s: &mut S) {
                s.$m(*self)
            }
            #[inline]
            fn get(r: &mut Reader<'_>, _: &'static str) -> Result<Self, DecodeError> {
                r.$m()
            }
        }
    };
}
scalar!(u8, u8);
scalar!(u32, u32);
scalar!(i32, i32);
scalar!(f32, f32);
scalar!(u64, u64);

impl UnvalidatedScalar for u8 {
    const WIRE_SIZE: usize = 1;
    #[inline(always)]
    fn from_wire_bytes(b: &[u8]) -> Self {
        b[0]
    }
}
impl UnvalidatedScalar for u32 {
    const WIRE_SIZE: usize = 4;
    #[inline(always)]
    fn from_wire_bytes(b: &[u8]) -> Self {
        le_u32(b, 0)
    }
}
impl UnvalidatedScalar for i32 {
    const WIRE_SIZE: usize = 4;
    #[inline(always)]
    fn from_wire_bytes(b: &[u8]) -> Self {
        le_i32(b, 0)
    }
}
impl UnvalidatedScalar for f32 {
    const WIRE_SIZE: usize = 4;
    #[inline(always)]
    fn from_wire_bytes(b: &[u8]) -> Self {
        le_f32(b, 0)
    }
}
impl UnvalidatedScalar for u64 {
    const WIRE_SIZE: usize = 8;
    #[inline(always)]
    fn from_wire_bytes(b: &[u8]) -> Self {
        le_u64(b, 0)
    }
}

impl Scalar for bool {
    #[inline]
    fn put<S: Sink>(&self, s: &mut S) {
        s.bool(*self)
    }
    #[inline]
    fn get(r: &mut Reader<'_>, field: &'static str) -> Result<Self, DecodeError> {
        r.bool(field)
    }
}
impl<T: Scalar + Copy + Default, const N: usize> Scalar for [T; N] {
    #[inline]
    fn put<S: Sink>(&self, s: &mut S) {
        self.iter().for_each(|v| v.put(s))
    }
    #[inline]
    fn get(r: &mut Reader<'_>, field: &'static str) -> Result<Self, DecodeError> {
        let mut out = [T::default(); N];
        for v in &mut out {
            *v = T::get(r, field)?;
        }
        Ok(out)
    }
}
impl<T: UnvalidatedScalar + Copy + Default, const N: usize> UnvalidatedScalar for [T; N] {
    const WIRE_SIZE: usize = T::WIRE_SIZE * N;
    #[inline(always)]
    fn from_wire_bytes(b: &[u8]) -> Self {
        core::array::from_fn(|i| T::from_wire_bytes(&b[i * T::WIRE_SIZE..]))
    }
}
/// Validated wire structs nested inside other wire structs (intentionally implements only
/// [`Scalar`], never [`UnvalidatedScalar`]).
macro_rules! nested {
    ($($t:ty),*) => {$(
        impl Scalar for $t {
            #[inline]
            fn put<S: Sink>(&self, s: &mut S) { Item::encode(self, s) }
            #[inline]
            fn get(r: &mut Reader<'_>, _: &'static str) -> Result<Self, DecodeError> { <$t as Item>::decode(r) }
        }
    )*};
}

wire_struct!(
    /// D3D11_BUFFER_DESC.
    BufferDesc { size: u32, bind_flags: u32, usage: u32, cpu_access: u32, misc_flags: u32, structure_stride: u32 }
);
wire_struct!(
    /// D3D11_TEXTURE2D_DESC (`format` = DXGI_FORMAT).
    Texture2DDesc {
        width: u32, height: u32, mip_levels: u32, array_size: u32, format: u32,
        sample_count: u32, sample_quality: u32, usage: u32, bind_flags: u32, cpu_access: u32, misc_flags: u32,
    }
);
wire_struct!(
    /// D3D11_TEXTURE1D_DESC (1.1).
    Texture1DDesc {
        width: u32, mip_levels: u32, array_size: u32, format: u32,
        usage: u32, bind_flags: u32, cpu_access: u32, misc_flags: u32,
    }
);
wire_struct!(
    /// D3D11_TEXTURE3D_DESC (1.1).
    Texture3DDesc {
        width: u32, height: u32, depth: u32, mip_levels: u32, format: u32,
        usage: u32, bind_flags: u32, cpu_access: u32, misc_flags: u32,
    }
);
wire_struct!(
    /// RTV/DSV/SRV description. `dimension` = D3D11_*_DIMENSION of the view kind;
    /// `mip` = MipSlice (RTV/DSV) or MostDetailedMip (SRV); `mip_levels` SRV only.
    /// `first_slice`/`slices`: the array range; FirstWSlice/WSize for 3D RTVs. (1.1: views
    /// of 1D and 3D textures use this same command with their D3D11 dimension values.)
    ViewDesc { resource: u32, format: u32, dimension: u32, mip: u32, mip_levels: u32, first_slice: u32, slices: u32 }
);
/// Values of [`RtBlend`] beyond D3D11's (protocol 1.23). A producer sends them only to a
/// consumer of that version.
pub mod blend_ext {
    /// `RtBlend::write_mask` bit 4: the target is an A8_UNORM view stored as R8_UNORM, so the
    /// pixel function writes its SV_Target alpha into red (`vmmate_dxbc::msl::Options::
    /// alpha_to_red`, `vmmate_dxil::Options::alpha_to_red` for DXIL). The consumer keeps the bit in the resolved blend state (pipeline key,
    /// manifest) and strips it before Metal sees the mask.
    pub const ALPHA_TO_RED: u8 = 0x10;
    /// Blend factors D3D11 leaves unused (12 and 13): the blend constant's alpha (Metal
    /// `BlendAlpha`, `OneMinusBlendAlpha`), for a colour channel that holds alpha.
    pub const BLEND_FACTOR_ALPHA: u8 = 12;
    pub const INV_BLEND_FACTOR_ALPHA: u8 = 13;
}

wire_struct!(
    validated
    /// D3D11_RENDER_TARGET_BLEND_DESC (blend factors/ops as D3D11 enum values, plus
    /// [`blend_ext`] from protocol 1.23).
    RtBlend { enable: bool, src: u8, dst: u8, op: u8, src_alpha: u8, dst_alpha: u8, op_alpha: u8, write_mask: u8 }
);
wire_struct!(
    /// D3D11_DEPTH_STENCILOP_DESC.
    StencilFace { fail: u8, depth_fail: u8, pass: u8, func: u8 }
);
nested!(RtBlend);
wire_struct!(
    /// D3D11_UNORDERED_ACCESS_VIEW_DESC (1.3). `dimension` = D3D11_UAV_DIMENSION (BUFFER 1,
    /// TEXTURE1D 2, TEXTURE1DARRAY 3, TEXTURE2D 4, TEXTURE2DARRAY 5, TEXTURE3D 8).
    /// Buffers: `first`/`count` = FirstElement/NumElements, `flags` = D3D11_BUFFER_UAV_FLAG
    /// (RAW 1, APPEND 2, COUNTER 4); textures: `mip` = MipSlice, `first`/`count` =
    /// FirstArraySlice/ArraySize (FirstWSlice/WSize for 3D).
    UavDesc { resource: u32, format: u32, dimension: u32, mip: u32, first: u32, count: u32, flags: u32 }
);
wire_struct!(
    validated
    /// D3D11_BLEND_DESC.
    BlendDesc { alpha_to_coverage: bool, independent_blend: bool, targets: [RtBlend; 8] }
);
wire_struct!(
    validated
    /// D3D11_RASTERIZER_DESC.
    RasterizerDesc {
        fill: u32, cull: u32, front_ccw: bool, depth_bias: i32, depth_bias_clamp: f32,
        slope_scaled_depth_bias: f32, depth_clip: bool, scissor: bool, multisample: bool, antialiased_line: bool,
    }
);
wire_struct!(
    validated
    /// D3D11_DEPTH_STENCIL_DESC.
    DepthStencilDesc {
        depth_enable: bool, depth_write: bool, depth_func: u8, stencil_enable: bool,
        stencil_read_mask: u8, stencil_write_mask: u8, front: StencilFace, back: StencilFace,
    }
);
wire_struct!(
    /// D3D11_SAMPLER_DESC.
    SamplerDesc {
        filter: u32, address: [u32; 3], mip_lod_bias: f32, max_anisotropy: u32,
        comparison: u32, border: [f32; 4], min_lod: f32, max_lod: f32,
    }
);
wire_struct!(
    /// D3D11_BOX.
    Box3 { left: u32, top: u32, front: u32, right: u32, bottom: u32, back: u32 }
);
wire_struct!(
    /// A stream-output declaration entry resolved against the shader's output signature:
    /// output `register` (0xff = a gap of `count` 32-bit words), its components `lane ..
    /// lane + count`, written to target `slot` (0..3) after the slot's previous entries.
    SoDecl { register: u8, lane: u8, count: u8, slot: u8 }
);
wire_struct!(
    /// Vertex buffer binding: buffer id (0 = unbind), stride, offset.
    VertexBuffer { buffer: u32, stride: u32, offset: u32 }
);
wire_struct!(
    /// D3D11_VIEWPORT.
    Viewport { x: f32, y: f32, width: f32, height: f32, min_depth: f32, max_depth: f32 }
);
wire_struct!(
    /// D3D11_RECT.
    Rect { left: i32, top: i32, right: i32, bottom: i32 }
);
wire_struct!(
    /// Pipeline key pieces (the consumer hashes these + the pass's formats).
    /// `rt_formats` are DXGI formats of render targets 0..8 (0 = unused).
    PipelineState {
        vs: u32, ps: u32, input_layout: u32, blend: u32, rasterizer: u32, depth_stencil: u32,
        topology: u32, sample_mask: u32, rt_formats: [u32; 8], depth_format: u32, sample_count: u32,
    }
);
wire_struct!(
    /// [`Ext::Upscale`]'s settings, already in MetalFX's conventions (vmmate-upscale converts
    /// the FFX / NGX inputs): `kind` 0 = spatial (color only), 1 = temporal; `render` the
    /// rendered top-left part of the inputs (dynamic resolution); `jitter` MetalFX's jitter
    /// offset in input pixels; `motion_scale` multiplies the motion vectors into input pixels
    /// (current -> previous, y down); `flags` [`upscale_flags`].
    UpscaleParams {
        kind: u32, render_width: u32, render_height: u32, jitter: [f32; 2], motion_scale: [f32; 2],
        pre_exposure: f32, flags: u32,
    }
);
wire_struct!(
    /// Dynamic (non-pipeline) state: OMSetBlendState factor, OMSetDepthStencilState ref.
    DynamicState { blend_factor: [f32; 4], stencil_ref: u32 }
);
wire_struct!(
    /// Depth/stencil attachment of a pass (`dsv` 0 = none).
    DepthAttachment { dsv: u32, depth_load: u32, clear_depth: f32, stencil_load: u32, clear_stencil: u8 }
);

/// A color attachment of a pass.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ColorAttachment {
    pub rtv: u32,
    pub load: LoadAction,
    pub clear: [f32; 4],
}

impl<'a> Item<'a> for ColorAttachment {
    fn encode<S: Sink>(&self, s: &mut S) {
        s.u32(self.rtv);
        s.u32(self.load as u32);
        self.clear.iter().for_each(|&c| s.f32(c));
    }
    fn decode(r: &mut Reader<'a>) -> Result<Self, DecodeError> {
        Ok(ColorAttachment {
            rtv: r.u32()?,
            load: LoadAction::decode(r)?,
            clear: Scalar::get(r, "clear")?,
        })
    }
}

/// D3D11_INPUT_ELEMENT_DESC. Wire: `u32 name_len` + name bytes (ASCII, no NUL), then
/// semantic_index, format, input_slot, aligned_byte_offset, per_instance (u8), step_rate.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct InputElement<'a> {
    pub semantic: &'a [u8],
    pub semantic_index: u32,
    pub format: u32,
    pub input_slot: u32,
    pub aligned_byte_offset: u32,
    pub per_instance: bool,
    pub instance_step_rate: u32,
}

impl<'a> Item<'a> for InputElement<'a> {
    fn encode<S: Sink>(&self, s: &mut S) {
        s.u32(self.semantic.len() as u32);
        s.put(self.semantic);
        s.u32(self.semantic_index);
        s.u32(self.format);
        s.u32(self.input_slot);
        s.u32(self.aligned_byte_offset);
        s.bool(self.per_instance);
        s.u32(self.instance_step_rate);
    }
    fn decode(r: &mut Reader<'a>) -> Result<Self, DecodeError> {
        let n = r.u32()?;
        if n > limits::SEMANTIC_NAME {
            return Err(r.bad("semantic name length"));
        }
        let semantic = r.take(n as usize)?;
        let e = InputElement {
            semantic,
            semantic_index: r.u32()?,
            format: r.u32()?,
            input_slot: r.u32()?,
            aligned_byte_offset: r.u32()?,
            per_instance: r.bool("per_instance")?,
            instance_step_rate: r.u32()?,
        };
        if e.input_slot >= limits::VERTEX_BUFFERS {
            return Err(r.bad("input slot"));
        }
        Ok(e)
    }
}

// Compile-time pin of FIXED_UNVALIDATED_LEN for all 22 wire_struct! types + u32/ColorAttachment/InputElement.
const _: () = {
    const fn eq(a: Option<usize>, b: Option<usize>) -> bool {
        match (a, b) {
            (Some(x), Some(y)) => x == y,
            (None, None) => true,
            _ => false,
        }
    }
    assert!(eq(<u32 as Item>::FIXED_UNVALIDATED_LEN, Some(4)));
    assert!(eq(<BufferDesc as Item>::FIXED_UNVALIDATED_LEN, Some(24)));
    assert!(eq(<Texture2DDesc as Item>::FIXED_UNVALIDATED_LEN, Some(44)));
    assert!(eq(<Texture1DDesc as Item>::FIXED_UNVALIDATED_LEN, Some(32)));
    assert!(eq(<Texture3DDesc as Item>::FIXED_UNVALIDATED_LEN, Some(36)));
    assert!(eq(<ViewDesc as Item>::FIXED_UNVALIDATED_LEN, Some(28)));
    assert!(eq(<StencilFace as Item>::FIXED_UNVALIDATED_LEN, Some(4)));
    assert!(eq(<UavDesc as Item>::FIXED_UNVALIDATED_LEN, Some(28)));
    assert!(eq(<SamplerDesc as Item>::FIXED_UNVALIDATED_LEN, Some(52)));
    assert!(eq(<Box3 as Item>::FIXED_UNVALIDATED_LEN, Some(24)));
    assert!(eq(<SoDecl as Item>::FIXED_UNVALIDATED_LEN, Some(4)));
    assert!(eq(<VertexBuffer as Item>::FIXED_UNVALIDATED_LEN, Some(12)));
    assert!(eq(<Viewport as Item>::FIXED_UNVALIDATED_LEN, Some(24)));
    assert!(eq(<Rect as Item>::FIXED_UNVALIDATED_LEN, Some(16)));
    assert!(eq(<PipelineState as Item>::FIXED_UNVALIDATED_LEN, Some(72)));
    assert!(eq(<UpscaleParams as Item>::FIXED_UNVALIDATED_LEN, Some(36)));
    assert!(eq(<DynamicState as Item>::FIXED_UNVALIDATED_LEN, Some(20)));
    assert!(eq(
        <DepthAttachment as Item>::FIXED_UNVALIDATED_LEN,
        Some(17)
    ));
    assert!(eq(<TileRun as Item>::FIXED_UNVALIDATED_LEN, Some(24)));
    // Validated or variable-length items must stay None.
    assert!(eq(<RtBlend as Item>::FIXED_UNVALIDATED_LEN, None));
    assert!(eq(<BlendDesc as Item>::FIXED_UNVALIDATED_LEN, None));
    assert!(eq(<RasterizerDesc as Item>::FIXED_UNVALIDATED_LEN, None));
    assert!(eq(<DepthStencilDesc as Item>::FIXED_UNVALIDATED_LEN, None));
    assert!(eq(<ColorAttachment as Item>::FIXED_UNVALIDATED_LEN, None));
    assert!(eq(<InputElement<'_> as Item>::FIXED_UNVALIDATED_LEN, None));
};

/// One decoded (or to-be-encoded) command.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Cmd<'a> {
    CreateBuffer {
        id: u32,
        desc: BufferDesc,
        init: Data<'a>,
    },
    /// `init`: subresource 0 with row pitch `row_pitch` (other subresources via UpdateSubresource).
    CreateTexture2D {
        id: u32,
        desc: Texture2DDesc,
        row_pitch: u32,
        init: Data<'a>,
    },
    CreateView {
        id: u32,
        kind: ViewKind,
        desc: ViewDesc,
    },
    /// DXBC bytes; translated + compiled consumer-side (cache by DXBC hash).
    CreateShader {
        id: u32,
        stage: ShaderStage,
        dxbc: Data<'a>,
    },
    /// `signature`: the DXBC passed to CreateInputLayout (for its input signature).
    CreateInputLayout {
        id: u32,
        elements: List<'a, InputElement<'a>>,
        signature: Data<'a>,
    },
    CreateBlendState {
        id: u32,
        desc: BlendDesc,
    },
    CreateRasterizerState {
        id: u32,
        desc: RasterizerDesc,
    },
    CreateDepthStencilState {
        id: u32,
        desc: DepthStencilDesc,
    },
    CreateSampler {
        id: u32,
        desc: SamplerDesc,
    },
    /// Release any object id.
    Destroy {
        id: u32,
    },
    UpdateSubresource {
        id: u32,
        subresource: u32,
        dst_box: Option<Box3>,
        row_pitch: u32,
        depth_pitch: u32,
        data: Data<'a>,
    },
    BeginPass {
        colors: List<'a, ColorAttachment>,
        depth: DepthAttachment,
    },
    EndPass,
    SetState {
        state: PipelineState,
    },
    SetDynamic {
        state: DynamicState,
    },
    SetVertexBuffers {
        start_slot: u32,
        buffers: List<'a, VertexBuffer>,
    },
    /// `format` = DXGI_FORMAT_R16_UINT or R32_UINT.
    SetIndexBuffer {
        buffer: u32,
        format: u32,
        offset: u32,
    },
    /// Bind `size` bytes of a buffer at `offset` (0 size = whole buffer, id 0 = unbind).
    SetConstantBuffer {
        stage: ShaderStage,
        slot: u32,
        buffer: u32,
        offset: u32,
        size: u32,
    },
    /// Small constant buffers (< 4 KiB) inline in the stream (Metal setVertexBytes).
    SetConstantBytes {
        stage: ShaderStage,
        slot: u32,
        bytes: &'a [u8],
    },
    SetShaderResources {
        stage: ShaderStage,
        start_slot: u32,
        views: List<'a, u32>,
    },
    SetSamplers {
        stage: ShaderStage,
        start_slot: u32,
        samplers: List<'a, u32>,
    },
    SetViewports {
        viewports: List<'a, Viewport>,
    },
    SetScissors {
        rects: List<'a, Rect>,
    },
    /// Out-of-pass clears (the producer folds clears into BeginPass when it can).
    ClearRenderTargetView {
        rtv: u32,
        color: [f32; 4],
    },
    ClearDepthStencilView {
        dsv: u32,
        flags: u32,
        depth: f32,
        stencil: u8,
    },
    Draw {
        vertex_count: u32,
        instance_count: u32,
        start_vertex: u32,
        start_instance: u32,
    },
    DrawIndexed {
        index_count: u32,
        instance_count: u32,
        start_index: u32,
        base_vertex: i32,
        start_instance: u32,
    },
    /// Present texture `texture` into window `hwnd`.
    Present {
        texture: u32,
        hwnd: u64,
        sync_interval: u32,
        flags: u32,
    },
    /// The consumer signals `value` (ring header `completed_fence`) once everything before
    /// it has completed on the GPU; the producer recycles upload-heap space by it.
    Fence {
        value: u64,
    },
}

impl<'a> Cmd<'a> {
    pub fn opcode(&self) -> u16 {
        match self {
            Cmd::CreateBuffer { .. } => op::CREATE_BUFFER,
            Cmd::CreateTexture2D { .. } => op::CREATE_TEXTURE2D,
            Cmd::CreateView { .. } => op::CREATE_VIEW,
            Cmd::CreateShader { .. } => op::CREATE_SHADER,
            Cmd::CreateInputLayout { .. } => op::CREATE_INPUT_LAYOUT,
            Cmd::CreateBlendState { .. } => op::CREATE_BLEND_STATE,
            Cmd::CreateRasterizerState { .. } => op::CREATE_RASTERIZER_STATE,
            Cmd::CreateDepthStencilState { .. } => op::CREATE_DEPTH_STENCIL_STATE,
            Cmd::CreateSampler { .. } => op::CREATE_SAMPLER,
            Cmd::Destroy { .. } => op::DESTROY,
            Cmd::UpdateSubresource { .. } => op::UPDATE_SUBRESOURCE,
            Cmd::BeginPass { .. } => op::BEGIN_PASS,
            Cmd::EndPass => op::END_PASS,
            Cmd::SetState { .. } => op::SET_STATE,
            Cmd::SetDynamic { .. } => op::SET_DYNAMIC,
            Cmd::SetVertexBuffers { .. } => op::SET_VERTEX_BUFFERS,
            Cmd::SetIndexBuffer { .. } => op::SET_INDEX_BUFFER,
            Cmd::SetConstantBuffer { .. } => op::SET_CONSTANT_BUFFER,
            Cmd::SetConstantBytes { .. } => op::SET_CONSTANT_BYTES,
            Cmd::SetShaderResources { .. } => op::SET_SHADER_RESOURCES,
            Cmd::SetSamplers { .. } => op::SET_SAMPLERS,
            Cmd::SetViewports { .. } => op::SET_VIEWPORTS,
            Cmd::SetScissors { .. } => op::SET_SCISSORS,
            Cmd::ClearRenderTargetView { .. } => op::CLEAR_RTV,
            Cmd::ClearDepthStencilView { .. } => op::CLEAR_DSV,
            Cmd::Draw { .. } => op::DRAW,
            Cmd::DrawIndexed { .. } => op::DRAW_INDEXED,
            Cmd::Present { .. } => op::PRESENT,
            Cmd::Fence { .. } => op::FENCE,
        }
    }

    /// Writes the payload (no record header).
    pub fn encode_payload<S: Sink>(&self, s: &mut S) {
        match *self {
            Cmd::CreateBuffer { id, desc, init } => {
                s.u32(id);
                desc.encode(s);
                init.encode(s);
            }
            Cmd::CreateTexture2D {
                id,
                desc,
                row_pitch,
                init,
            } => {
                s.u32(id);
                desc.encode(s);
                s.u32(row_pitch);
                init.encode(s);
            }
            Cmd::CreateView { id, kind, desc } => {
                s.u32(id);
                s.u32(kind as u32);
                desc.encode(s);
            }
            Cmd::CreateShader { id, stage, dxbc } => {
                s.u32(id);
                s.u32(stage as u32);
                dxbc.encode(s);
            }
            Cmd::CreateInputLayout {
                id,
                elements,
                signature,
            } => {
                s.u32(id);
                elements.encode(s);
                signature.encode(s);
            }
            Cmd::CreateBlendState { id, desc } => {
                s.u32(id);
                desc.encode(s);
            }
            Cmd::CreateRasterizerState { id, desc } => {
                s.u32(id);
                desc.encode(s);
            }
            Cmd::CreateDepthStencilState { id, desc } => {
                s.u32(id);
                desc.encode(s);
            }
            Cmd::CreateSampler { id, desc } => {
                s.u32(id);
                desc.encode(s);
            }
            Cmd::Destroy { id } => s.u32(id),
            Cmd::UpdateSubresource {
                id,
                subresource,
                dst_box,
                row_pitch,
                depth_pitch,
                data,
            } => {
                s.u32(id);
                s.u32(subresource);
                encode_box(s, dst_box);
                s.u32(row_pitch);
                s.u32(depth_pitch);
                data.encode(s);
            }
            Cmd::BeginPass { colors, depth } => {
                colors.encode(s);
                depth.encode(s);
            }
            Cmd::EndPass => {}
            Cmd::SetState { state } => state.encode(s),
            Cmd::SetDynamic { state } => state.encode(s),
            Cmd::SetVertexBuffers {
                start_slot,
                buffers,
            } => {
                s.u32(start_slot);
                buffers.encode(s);
            }
            Cmd::SetIndexBuffer {
                buffer,
                format,
                offset,
            } => {
                s.u32(buffer);
                s.u32(format);
                s.u32(offset);
            }
            Cmd::SetConstantBuffer {
                stage,
                slot,
                buffer,
                offset,
                size,
            } => {
                s.u32(stage as u32);
                s.u32(slot);
                s.u32(buffer);
                s.u32(offset);
                s.u32(size);
            }
            Cmd::SetConstantBytes { stage, slot, bytes } => {
                s.u32(stage as u32);
                s.u32(slot);
                s.u32(bytes.len() as u32);
                s.put(bytes);
            }
            Cmd::SetShaderResources {
                stage,
                start_slot,
                views: ids,
            }
            | Cmd::SetSamplers {
                stage,
                start_slot,
                samplers: ids,
            } => {
                s.u32(stage as u32);
                s.u32(start_slot);
                ids.encode(s);
            }
            Cmd::SetViewports { viewports } => viewports.encode(s),
            Cmd::SetScissors { rects } => rects.encode(s),
            Cmd::ClearRenderTargetView { rtv, color } => {
                s.u32(rtv);
                color.iter().for_each(|&c| s.f32(c));
            }
            Cmd::ClearDepthStencilView {
                dsv,
                flags,
                depth,
                stencil,
            } => {
                s.u32(dsv);
                s.u32(flags);
                s.f32(depth);
                s.u8(stencil);
            }
            Cmd::Draw {
                vertex_count,
                instance_count,
                start_vertex,
                start_instance,
            } => {
                s.u32(vertex_count);
                s.u32(instance_count);
                s.u32(start_vertex);
                s.u32(start_instance);
            }
            Cmd::DrawIndexed {
                index_count,
                instance_count,
                start_index,
                base_vertex,
                start_instance,
            } => {
                s.u32(index_count);
                s.u32(instance_count);
                s.u32(start_index);
                s.i32(base_vertex);
                s.u32(start_instance);
            }
            Cmd::Present {
                texture,
                hwnd,
                sync_interval,
                flags,
            } => {
                s.u32(texture);
                s.u64(hwnd);
                s.u32(sync_interval);
                s.u32(flags);
            }
            Cmd::Fence { value } => s.u64(value),
        }
    }

    /// Payload length in bytes.
    pub fn payload_len(&self) -> usize {
        let mut c = crate::wire::Counter(0);
        self.encode_payload(&mut c);
        c.0
    }

    /// Decodes and validates one payload. Never panics; any malformed input is an error.
    pub fn decode(opcode: u16, flags: u16, payload: &'a [u8]) -> Result<Cmd<'a>, DecodeError> {
        if flags != 0 {
            return Err(DecodeError::BadFlags { opcode, flags });
        }
        decode_core(
            opcode,
            payload,
            |c| c,
            |op, _| Err(DecodeError::UnknownOpcode(op)),
        )
    }
}

/// Slow sequential decoder for `op::SET_CONSTANT_BUFFER` when `payload.len() != 20`,
/// preserving exact multi-fault error precedence (e.g. `BadValue("shader stage")` before
/// `Truncated`, or `BadValue("slot range")` before `TrailingBytes`).
#[cold]
#[inline(never)]
fn decode_set_constant_buffer_slow<'a>(
    opcode: u16,
    payload: &'a [u8],
) -> Result<Cmd<'a>, DecodeError> {
    let mut r = Reader::new(payload, opcode);
    let c = Cmd::SetConstantBuffer {
        stage: ShaderStage::decode_bound(&mut r)?,
        slot: r.u32()?,
        buffer: r.u32()?,
        offset: r.u32()?,
        size: r.u32()?,
    };
    if let Cmd::SetConstantBuffer { slot, .. } = c {
        slots_fit(&r, slot, 1, limits::CONSTANT_BUFFERS)?;
    }
    r.finish()?;
    Ok(c)
}

/// Shared single-dispatch Core decoder used by both [`Cmd::decode`] and [`Any::decode`].
/// Caller must already have rejected `flags != 0`. Each arm constructs `wrap(Cmd::Variant { .. })`
/// directly at return so `Any::decode` writes into its caller's `sret` slot without copying a
/// full `Cmd` temporary.
#[inline(always)]
fn decode_core<'a, R>(
    opcode: u16,
    payload: &'a [u8],
    wrap: impl FnOnce(Cmd<'a>) -> R,
    on_unknown: impl FnOnce(u16, &'a [u8]) -> Result<R, DecodeError>,
) -> Result<R, DecodeError> {
    match opcode {
        // 12 validation-free fixed-size Core arms (single exact-length check, no Reader):
        op::END_PASS => {
            exact_payload::<0>(payload, opcode)?;
            Ok(wrap(Cmd::EndPass))
        }
        op::DESTROY => {
            let b = exact_payload::<4>(payload, opcode)?;
            Ok(wrap(Cmd::Destroy { id: le_u32(b, 0) }))
        }
        op::FENCE => {
            let b = exact_payload::<8>(payload, opcode)?;
            Ok(wrap(Cmd::Fence {
                value: le_u64(b, 0),
            }))
        }
        op::SET_INDEX_BUFFER => {
            let b = exact_payload::<12>(payload, opcode)?;
            Ok(wrap(Cmd::SetIndexBuffer {
                buffer: le_u32(b, 0),
                format: le_u32(b, 4),
                offset: le_u32(b, 8),
            }))
        }
        op::CLEAR_DSV => {
            let b = exact_payload::<13>(payload, opcode)?;
            Ok(wrap(Cmd::ClearDepthStencilView {
                dsv: le_u32(b, 0),
                flags: le_u32(b, 4),
                depth: le_f32(b, 8),
                stencil: b[12],
            }))
        }
        op::DRAW => {
            let b = exact_payload::<16>(payload, opcode)?;
            Ok(wrap(Cmd::Draw {
                vertex_count: le_u32(b, 0),
                instance_count: le_u32(b, 4),
                start_vertex: le_u32(b, 8),
                start_instance: le_u32(b, 12),
            }))
        }
        op::SET_DYNAMIC => {
            let b = exact_payload::<{ <DynamicState as UnvalidatedScalar>::WIRE_SIZE }>(
                payload, opcode,
            )?;
            Ok(wrap(Cmd::SetDynamic {
                state: DynamicState::from_wire_array(b),
            }))
        }
        op::CLEAR_RTV => {
            let b = exact_payload::<20>(payload, opcode)?;
            Ok(wrap(Cmd::ClearRenderTargetView {
                rtv: le_u32(b, 0),
                color: [le_f32(b, 4), le_f32(b, 8), le_f32(b, 12), le_f32(b, 16)],
            }))
        }
        op::DRAW_INDEXED => {
            let b = exact_payload::<20>(payload, opcode)?;
            Ok(wrap(Cmd::DrawIndexed {
                index_count: le_u32(b, 0),
                instance_count: le_u32(b, 4),
                start_index: le_u32(b, 8),
                base_vertex: le_i32(b, 12),
                start_instance: le_u32(b, 16),
            }))
        }
        op::PRESENT => {
            let b = exact_payload::<20>(payload, opcode)?;
            Ok(wrap(Cmd::Present {
                texture: le_u32(b, 0),
                hwnd: le_u64(b, 4),
                sync_interval: le_u32(b, 12),
                flags: le_u32(b, 16),
            }))
        }
        op::CREATE_SAMPLER => {
            let b = exact_payload::<{ 4 + <SamplerDesc as UnvalidatedScalar>::WIRE_SIZE }>(
                payload, opcode,
            )?;
            Ok(wrap(Cmd::CreateSampler {
                id: le_u32(b, 0),
                desc: <SamplerDesc as UnvalidatedScalar>::from_wire_bytes(&b[4..]),
            }))
        }
        op::SET_STATE => {
            let b = exact_payload::<{ <PipelineState as UnvalidatedScalar>::WIRE_SIZE }>(
                payload, opcode,
            )?;
            Ok(wrap(Cmd::SetState {
                state: PipelineState::from_wire_array(b),
            }))
        }
        // Validated fixed-size hot arm: 20-byte fast path with cold sequential fallback.
        op::SET_CONSTANT_BUFFER => {
            if let Ok(b) = <&[u8; 20]>::try_from(payload) {
                let stage = ShaderStage::from_bound_u32(le_u32(b, 0), opcode)?;
                let slot = le_u32(b, 4);
                if slot >= limits::CONSTANT_BUFFERS {
                    return Err(DecodeError::BadValue {
                        opcode,
                        field: "slot range",
                    });
                }
                return Ok(wrap(Cmd::SetConstantBuffer {
                    stage,
                    slot,
                    buffer: le_u32(b, 8),
                    offset: le_u32(b, 12),
                    size: le_u32(b, 16),
                }));
            }
            decode_set_constant_buffer_slow(opcode, payload).map(wrap)
        }
        // Remaining 16 Core arms (variable-length Data/List or validated creates):
        op::CREATE_BUFFER => {
            let mut r = Reader::new(payload, opcode);
            let id = r.u32()?;
            let desc = Item::decode(&mut r)?;
            let init = Data::decode(&mut r)?;
            r.finish()?;
            Ok(wrap(Cmd::CreateBuffer { id, desc, init }))
        }
        op::CREATE_TEXTURE2D => {
            let mut r = Reader::new(payload, opcode);
            let id = r.u32()?;
            let desc = Item::decode(&mut r)?;
            let row_pitch = r.u32()?;
            let init = Data::decode(&mut r)?;
            r.finish()?;
            Ok(wrap(Cmd::CreateTexture2D {
                id,
                desc,
                row_pitch,
                init,
            }))
        }
        op::CREATE_VIEW => {
            let mut r = Reader::new(payload, opcode);
            let id = r.u32()?;
            let kind = ViewKind::decode(&mut r)?;
            let desc = Item::decode(&mut r)?;
            r.finish()?;
            Ok(wrap(Cmd::CreateView { id, kind, desc }))
        }
        op::CREATE_SHADER => {
            let mut r = Reader::new(payload, opcode);
            let id = r.u32()?;
            let stage = ShaderStage::decode(&mut r)?;
            let dxbc = Data::decode(&mut r)?;
            r.finish()?;
            Ok(wrap(Cmd::CreateShader { id, stage, dxbc }))
        }
        op::CREATE_INPUT_LAYOUT => {
            let mut r = Reader::new(payload, opcode);
            let id = r.u32()?;
            let elements = List::decode(&mut r, limits::INPUT_ELEMENTS, "input elements")?;
            let signature = Data::decode(&mut r)?;
            r.finish()?;
            Ok(wrap(Cmd::CreateInputLayout {
                id,
                elements,
                signature,
            }))
        }
        op::CREATE_BLEND_STATE => {
            let mut r = Reader::new(payload, opcode);
            let id = r.u32()?;
            let desc = Item::decode(&mut r)?;
            r.finish()?;
            Ok(wrap(Cmd::CreateBlendState { id, desc }))
        }
        op::CREATE_RASTERIZER_STATE => {
            let mut r = Reader::new(payload, opcode);
            let id = r.u32()?;
            let desc = Item::decode(&mut r)?;
            r.finish()?;
            Ok(wrap(Cmd::CreateRasterizerState { id, desc }))
        }
        op::CREATE_DEPTH_STENCIL_STATE => {
            let mut r = Reader::new(payload, opcode);
            let id = r.u32()?;
            let desc = Item::decode(&mut r)?;
            r.finish()?;
            Ok(wrap(Cmd::CreateDepthStencilState { id, desc }))
        }
        op::UPDATE_SUBRESOURCE => {
            let mut r = Reader::new(payload, opcode);
            let id = r.u32()?;
            let subresource = r.u32()?;
            let dst_box = decode_box(&mut r)?;
            let row_pitch = r.u32()?;
            let depth_pitch = r.u32()?;
            let data = Data::decode(&mut r)?;
            r.finish()?;
            Ok(wrap(Cmd::UpdateSubresource {
                id,
                subresource,
                dst_box,
                row_pitch,
                depth_pitch,
                data,
            }))
        }
        op::BEGIN_PASS => {
            let mut r = Reader::new(payload, opcode);
            let colors = List::decode(&mut r, limits::RENDER_TARGETS, "color attachments")?;
            let depth: DepthAttachment = Item::decode(&mut r)?;
            if depth.depth_load > LoadAction::DontCare as u32
                || depth.stencil_load > LoadAction::DontCare as u32
            {
                return Err(r.bad("depth load action"));
            }
            r.finish()?;
            Ok(wrap(Cmd::BeginPass { colors, depth }))
        }
        op::SET_VERTEX_BUFFERS => {
            let mut r = Reader::new(payload, opcode);
            let start_slot = r.u32()?;
            let buffers: List<'_, VertexBuffer> =
                List::decode(&mut r, limits::VERTEX_BUFFERS, "vertex buffers")?;
            slots_fit(&r, start_slot, buffers.len(), limits::VERTEX_BUFFERS)?;
            r.finish()?;
            Ok(wrap(Cmd::SetVertexBuffers {
                start_slot,
                buffers,
            }))
        }
        op::SET_CONSTANT_BYTES => {
            let mut r = Reader::new(payload, opcode);
            let stage = ShaderStage::decode_bound(&mut r)?;
            let slot = r.u32()?;
            slots_fit(&r, slot, 1, limits::CONSTANT_BUFFERS)?;
            let n = r.u32()?;
            if n > limits::INLINE_CONSTANTS {
                return Err(DecodeError::TooMany {
                    opcode,
                    field: "inline constant bytes",
                    count: n,
                });
            }
            let bytes = r.take(n as usize)?;
            r.finish()?;
            Ok(wrap(Cmd::SetConstantBytes { stage, slot, bytes }))
        }
        op::SET_SHADER_RESOURCES => {
            let mut r = Reader::new(payload, opcode);
            let stage = ShaderStage::decode_bound(&mut r)?;
            let start_slot = r.u32()?;
            let views: List<'_, u32> = List::decode(&mut r, limits::SHADER_RESOURCES, "bindings")?;
            slots_fit(&r, start_slot, views.len(), limits::SHADER_RESOURCES)?;
            r.finish()?;
            Ok(wrap(Cmd::SetShaderResources {
                stage,
                start_slot,
                views,
            }))
        }
        op::SET_SAMPLERS => {
            let mut r = Reader::new(payload, opcode);
            let stage = ShaderStage::decode_bound(&mut r)?;
            let start_slot = r.u32()?;
            let samplers: List<'_, u32> = List::decode(&mut r, limits::SAMPLERS, "bindings")?;
            slots_fit(&r, start_slot, samplers.len(), limits::SAMPLERS)?;
            r.finish()?;
            Ok(wrap(Cmd::SetSamplers {
                stage,
                start_slot,
                samplers,
            }))
        }
        op::SET_VIEWPORTS => {
            let mut r = Reader::new(payload, opcode);
            let viewports = List::decode(&mut r, limits::VIEWPORTS, "viewports")?;
            r.finish()?;
            Ok(wrap(Cmd::SetViewports { viewports }))
        }
        op::SET_SCISSORS => {
            let mut r = Reader::new(payload, opcode);
            let rects = List::decode(&mut r, limits::VIEWPORTS, "scissor rects")?;
            r.finish()?;
            Ok(wrap(Cmd::SetScissors { rects }))
        }
        _ => on_unknown(opcode, payload),
    }
}

/// Optional box on the wire: `bool present`, then the box if present.
fn encode_box<S: Sink>(s: &mut S, b: Option<Box3>) {
    match b {
        None => s.bool(false),
        Some(b) => {
            s.bool(true);
            b.encode(s);
        }
    }
}

#[inline]
fn decode_box(r: &mut Reader<'_>) -> Result<Option<Box3>, DecodeError> {
    Ok(if r.bool("has box")? {
        Some(Item::decode(r)?)
    } else {
        None
    })
}

/// `start + count <= max`, without overflow.
#[inline(always)]
fn slots_fit(r: &Reader<'_>, start: u32, count: usize, max: u32) -> Result<(), DecodeError> {
    match (start as u64).checked_add(count as u64) {
        Some(end) if end <= max as u64 => Ok(()),
        _ => Err(r.bad("slot range")),
    }
}

// ---------------------------------------------------------------- protocol 1.1

/// Protocol 1.1 commands (see the module docs for why they are not in [`Cmd`]).
///
/// Transfers (`Copy*`, `ResolveSubresource`, `GenerateMips`, `Readback`) never appear
/// inside a pass; they are ordered with respect to everything around them. Subresource
/// indices are D3D11's (`mip + slice * mip_levels`). For buffers a box is a byte range
/// (`left..right`, other fields 0..1) and `dst_x` a byte offset.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Ext<'a> {
    /// `init`: subresource 0 (mip 0 of slice 0), tightly packed; other subresources
    /// follow as `UpdateSubresource`.
    CreateTexture1D {
        id: u32,
        desc: Texture1DDesc,
        init: Data<'a>,
    },
    /// `init`: subresource 0 (mip 0) with row pitch `row_pitch` and slice pitch
    /// `depth_pitch` (other mips via `UpdateSubresource` with 3D boxes).
    CreateTexture3D {
        id: u32,
        desc: Texture3DDesc,
        row_pitch: u32,
        depth_pitch: u32,
        init: Data<'a>,
    },
    /// Whole-resource copy (same type, size and format family; D3D11 validates).
    CopyResource { dst: u32, src: u32 },
    /// `src_box` (None = whole source subresource) lands at (`dst_x`, `dst_y`, `dst_z`).
    CopySubresourceRegion {
        dst: u32,
        dst_subresource: u32,
        dst_x: u32,
        dst_y: u32,
        dst_z: u32,
        src: u32,
        src_subresource: u32,
        src_box: Option<Box3>,
    },
    /// Multisampled `src` subresource averaged into single-sampled `dst`, as `format`.
    ResolveSubresource {
        dst: u32,
        dst_subresource: u32,
        src: u32,
        src_subresource: u32,
        format: u32,
    },
    /// Fill mips below the view's most detailed mip of the view's texture (shader
    /// resource view id).
    GenerateMips { view: u32 },
    /// Copy `src_box` (None = whole subresource) of a resource into the upload heap at
    /// `offset`, `len` bytes, rows `row_pitch` apart and slices `depth_pitch` apart (the
    /// producer chooses tight pitches). The producer follows it with a `Fence` and reads the
    /// bytes once that fence completes; it owns the range until then.
    Readback {
        resource: u32,
        subresource: u32,
        src_box: Option<Box3>,
        offset: u64,
        len: u64,
        row_pitch: u32,
        depth_pitch: u32,
    },
    /// 1.2, a hint for the `Present` that immediately follows it: only the rectangle
    /// `left..right` x `top..bottom` of the presented texture changed since the previous
    /// Present of the same swap chain (DXGI `Present1` dirty rects, as their bounding
    /// box). A consumer may copy just that region; one that ignores the hint (or a 1.1
    /// consumer, to which it is an unknown opcode) presents the whole texture, which is
    /// always correct. The decoder checks `left < right` and `top < bottom`.
    PresentRegion {
        left: u32,
        top: u32,
        right: u32,
        bottom: u32,
    },
    /// 1.3: an unordered access view of a buffer (typed, raw or structured) or a texture
    /// mip level (1D/2D, arrays, 3D).
    CreateUnorderedAccessView { id: u32, desc: UavDesc },
    /// 1.3: the compute shader (0 = none) later `Dispatch`es run. Compute state (shader,
    /// constant buffers, resources, samplers and UAVs of [`ShaderStage::Compute`]) is
    /// independent of passes: it persists until changed, and the producer sends changes
    /// only.
    SetComputeShader { shader: u32 },
    /// 1.3: UAVs `start_slot..` of the pixel (OMSetRenderTargetsAndUnorderedAccessViews;
    /// part of the pass state like other bindings) or compute stage (0 = unbind).
    /// `counts` is empty or holds one initial hidden-counter value per view (`u32::MAX` =
    /// keep the current one), for append/consume buffers.
    SetUnorderedAccessViews {
        stage: ShaderStage,
        start_slot: u32,
        views: List<'a, u32>,
        counts: List<'a, u32>,
    },
    /// 1.3: runs the compute shader on `x * y * z` thread groups (each at most
    /// `limits::DISPATCH_GROUPS`; 0 in any dimension runs nothing). Outside passes, like
    /// transfers.
    Dispatch { x: u32, y: u32, z: u32 },
    /// 1.3: `Dispatch` with the group counts read by the GPU from 3 `u32`s at byte
    /// `offset` (a multiple of 4) of `buffer` (counts above the limit run nothing).
    DispatchIndirect { buffer: u32, offset: u32 },
    /// `crate::MINOR_MESH`: a D3D12 DispatchMesh. The mesh shader is the one the pipeline
    /// state names as its vertex shader (a [`ShaderStage::Mesh`] shader there), with the
    /// state's pixel shader; `amplification` is the amplification shader (0 = none). Without
    /// `buffer` (0) the grid is `x * y * z` thread groups (each at most
    /// [`limits::MESH_GROUPS`], the product at most [`limits::MESH_GRID`]; 0 anywhere draws
    /// nothing); with one, the GPU reads the grid from 3 `u32`s at byte `offset` (a multiple
    /// of 4) of `buffer` (D3D12_DISPATCH_MESH_ARGUMENTS) and `x`, `y`, `z` are 0. The
    /// amplification shader's resources are the [`ShaderStage::Geometry`] bindings, the mesh
    /// shader's the [`ShaderStage::Vertex`] ones. Inside a pass, like `Cmd::Draw`.
    DispatchMesh {
        amplification: u32,
        x: u32,
        y: u32,
        z: u32,
        buffer: u32,
        offset: u32,
    },
    /// 1.3: ClearUnorderedAccessViewUint (`float` false: the low bits of each value, per
    /// channel) or ...Float (`float` true: `values` are f32 bit patterns converted to the
    /// view's format). Outside passes.
    ClearUnorderedAccessView {
        view: u32,
        float: bool,
        values: [u32; 4],
    },
    /// 1.3: writes the hidden counter of UAV `view` as a `u32` at byte `offset` (a
    /// multiple of 4) of buffer `dst`. Outside passes.
    CopyStructureCount { dst: u32, offset: u32, view: u32 },
    /// 1.4: from here on buffer `buffer`'s contents are the `len` bytes at `addr` in the
    /// producer's (= the consumer's) address space, which the producer writes directly
    /// (D3D11 Map of a dynamic buffer: WRITE_DISCARD picks another region, NO_OVERWRITE
    /// writes the current one where no queued GPU work reads). `addr` and `len` are
    /// multiples of [`BUFFER_MEMORY_ALIGN`] and `len` covers the buffer. The producer keeps
    /// the memory until the first Fence it emits after the buffer is destroyed (or the
    /// region replaced) has completed. Ordered like UpdateSubresource; may appear in passes.
    BufferMemory { buffer: u32, addr: u64, len: u64 },
    /// 1.5: `Readback` into producer memory instead of the upload heap: `len` bytes at
    /// `addr` (both multiples of [`BUFFER_MEMORY_ALIGN`]; the bytes start at `addr`). The
    /// consumer may have the GPU write them (no CPU wait in the consumer): they are in
    /// place once the next `Fence` completes, and the producer keeps the memory, untouched,
    /// until then. Lets the producer issue a readback when a copy lands in a CPU-readable
    /// resource and Map(READ) wait only if the GPU has not got there yet.
    ReadbackMemory {
        resource: u32,
        subresource: u32,
        src_box: Option<Box3>,
        addr: u64,
        len: u64,
        row_pitch: u32,
        depth_pitch: u32,
    },
    /// 1.6: the geometry shader of later draws (0 = none; GSSetShader). Part of the pass
    /// state like `SetState` (each BeginPass starts without one). Its constant buffers,
    /// resources and samplers are the [`ShaderStage::Geometry`] bindings. Draws with one
    /// bound run as Metal mesh draws (the consumer's object + mesh functions).
    SetGeometryShader { shader: u32 },
    /// 1.7: object `id` streams the output of `shader` (a geometry shader, or a vertex
    /// shader whose primitives pass through unchanged) to the stream-output targets as
    /// `entries` lay it out, each target's vertices `strides[n]` bytes apart (0 = the
    /// slot's declared size); `rasterize`: stream 0 is also drawn. Bound with
    /// `SetGeometryShader` like a geometry shader.
    CreateStreamOutput {
        id: u32,
        shader: u32,
        rasterize: bool,
        strides: [u32; 4],
        entries: List<'a, SoDecl>,
    },
    /// 1.7: SOSetTargets: buffer ids (0 = none) of the 4 targets; `offsets[n]` is where
    /// the next write to target n goes (`u32::MAX`: after what was written to it last).
    /// Not pass state: it persists until changed.
    SetStreamOutputTargets {
        buffers: [u32; 4],
        offsets: [u32; 4],
    },
    /// 1.7: DrawAuto: a non-indexed draw of the vertices stream output wrote to the
    /// buffer bound at vertex buffer slot 0 (its filled size minus the binding's offset,
    /// divided by the binding's stride), from vertex 0, one instance.
    DrawAuto,
    /// 1.24: DrawInstancedIndirect: a non-indexed draw whose vertex count, instance count,
    /// start vertex and start instance the GPU reads from \`crate::indirect::DRAW_LEN\` bytes
    /// (D3D11_DRAW_INSTANCED_INDIRECT_ARGS) at byte \`offset\` (a multiple of 4) of \`buffer\`.
    /// Inside a pass, like \`Cmd::Draw\`. The consumer checks the arguments against the bound
    /// buffers on the GPU and draws nothing for arguments that would read outside them
    /// (\`crate::indirect\`).
    DrawIndirect { buffer: u32, offset: u32 },
    /// 1.24: DrawIndexedInstancedIndirect: \`DrawIndirect\` with
    /// D3D11_DRAW_INDEXED_INSTANCED_INDIRECT_ARGS (\`crate::indirect::DRAW_INDEXED_LEN\` bytes:
    /// index count, instance count, start index, base vertex, start instance) and the bound
    /// index buffer.
    DrawIndexedIndirect { buffer: u32, offset: u32 },
    /// 1.33: the gate of a D3D12 ExecuteIndirect command, for the command that follows it,
    /// which is `DrawIndirect`, `DrawIndexedIndirect` or `DispatchIndirect` (the producer
    /// sends the two back to back; the consumer drops a gate no such command follows, and a
    /// gate it cannot decode or read refuses that command). With a count buffer (`buffer` not
    /// 0) the command runs only when the u32 at byte `offset` (a multiple of 4) of `buffer`
    /// is greater than `index`, its position in the call (`crate::indirect::counted_in`).
    /// `work` (0: none) caps the command's work, vertices or indices times instances, or
    /// thread groups (`crate::indirect::within_work`). A command failing either draws or
    /// dispatches nothing, decided on the GPU.
    IndirectCount {
        buffer: u32,
        offset: u32,
        index: u32,
        work: u32,
    },
    /// 1.34: buffer `buffer` holds the D3D12 GPU virtual addresses `va..va + len` (registered
    /// once per buffer; again moves it; its destruction removes it). Root CBVs in
    /// ExecuteIndirect records resolve through these ranges on the GPU (`crate::roots`). `len`
    /// 0 unregisters the buffer's range (its D3D12 resource is gone, while a descriptor may keep
    /// the buffer). A range that wraps or overlaps another buffer's, or past the table's
    /// `crate::roots::MAX_ENTRIES` (the producer mirrors the table and stops first), is ignored
    /// and counted.
    BufferVa { buffer: u32, va: u64, len: u64 },
    /// 1.34: the D3D12 ExecuteIndirect call whose gated commands follow: `n` records from byte
    /// `first` of buffer `args`, `stride` bytes apart, each command's arguments at byte `at`
    /// of its record, and the records' root arguments (`ops`, `crate::roots::encode`'s op
    /// list, empty when the signature sets none). The consumer validates a chunk of records'
    /// draws and fills their root constants and root CBV contents on the GPU in one pass, then
    /// binds record `i`'s before the gated command of index `i`, whose arguments must be record
    /// `i`'s; a gated command at or past `n`, out of order, or after a chunk it could not fill,
    /// runs nothing. Holds until `IndirectCallEnd`, the next `IndirectCall` or an indirect
    /// command without a gate; the producer sends `IndirectCallEnd` after the last record (a
    /// direct draw before it would read the last record's root arguments).
    IndirectCall {
        args: u32,
        first: u32,
        stride: u32,
        n: u32,
        at: u32,
        ops: List<'a, u32>,
    },
    /// 1.34: the end of the call an `IndirectCall` began (its scratch goes back to the pool).
    IndirectCallEnd,
    /// Pre-launch shader replay (docs/designs/shader-replay.md, `VMMATE_SHADER_REPLAY=1`): the
    /// executor creates the shaders of its `VMMATE_PIPELINES` directory's `replay.vpb` and the
    /// seed manifest's input layouts in first-use order, waits for the prewarm workers to build
    /// the seed's pipelines (or for `replay.stop`), and writes `replay.out`. Sent only by the
    /// controller's replay run (`VmmateShaderReplay`); a consumer started without
    /// `VMMATE_SHADER_REPLAY_RUN=1` ignores it. No payload.
    ShaderReplay,
    /// 1.8: the stream-output statistics of every stream-output draw (a geometry shader's
    /// varying output count only the GPU knows), counted since the executor started:
    /// primitives needed, then primitives written, as two little-endian u32 (wrapping),
    /// written to the heap at `offset` once the work before this command completed.
    ReadStreamOutputStatistics { offset: u64 },
    /// `crate::cmd::MINOR_SO12`: D3D12 SOSetTargets (docs/designs/d3d12-streamout.md). Target n is
    /// `sizes[n]` bytes of buffer `buffers[n]` (0 = none) from byte `offsets[n]`; its filled size
    /// (D3D12's BufferFilledSize) is the little-endian u32 at byte `filled_offsets[n]` of buffer
    /// `filled[n]` (0: a word of the consumer's own, 0 at this command). The draws start at that
    /// word's value and advance it on the GPU. Offsets and sizes are multiples of 4. Not pass state:
    /// it replaces the previous D3D12 targets until the next one.
    SetStreamOutputTargets12 {
        buffers: [u32; 4],
        offsets: [u64; 4],
        sizes: [u32; 4],
        filled: [u32; 4],
        filled_offsets: [u64; 4],
    },
    /// `crate::cmd::MINOR_SO12`: the stream-output statistics words (primitives needed, then written:
    /// two little-endian u32, wrapping, as [`Ext::ReadStreamOutputStatistics`] counts them) copied in
    /// queue order on the GPU to byte `offset` (a multiple of 4) of buffer `buffer`: the begin or
    /// end of a D3D12 SO statistics query.
    StreamOutputQuery { buffer: u32, offset: u64 },
    /// `crate::cmd::MINOR_SO12`: ResolveQueryData of `count` D3D12 SO statistics queries, on the GPU.
    /// Query i's begin and end words ([`Ext::StreamOutputQuery`]) are at bytes `src_offset + 16 i`
    /// and `+ 8` of buffer `src`; its D3D12_QUERY_DATA_SO_STATISTICS (NumPrimitivesWritten, then
    /// PrimitivesStorageNeeded, little-endian u64: end minus begin) goes to byte `dst_offset + 16 i`
    /// of buffer `dst` (both offsets multiples of 8). `zero`: zeros instead (streams 1-3, which
    /// nothing writes).
    ResolveStreamOutputQueries {
        src: u32,
        src_offset: u64,
        count: u32,
        dst: u32,
        dst_offset: u64,
        zero: bool,
    },
    /// 1.9: textures `luma` and `chroma` (fresh ids) over planes 0 and 1 of the consumer
    /// process's IOSurface `surface` (an `IOSurfaceID`): the two plane textures of a
    /// `width` x `height` NV12 (103) or P010 (104) texture, without a copy (decoded video
    /// frames; docs/designs/d3d11-planar-video.md). The surface must be biplanar with
    /// planes of at least those sizes; the textures retain it from the import on (until then
    /// the producer keeps it alive: see Lifetime).
    ///
    /// Use count: the producer has taken one use of the surface for this import
    /// (`IOSurfaceIncrementUseCount`, on the side that hands the surface out, before the
    /// texture is created: a decoder's pool does not reuse a surface in use). The consumer
    /// adopts it: it gives it back once both textures are destroyed and the GPU finished
    /// the work that may read them, or at once when it refuses the import (an unknown
    /// surface has no use to give back).
    ///
    /// Lifetime: the producer keeps the surface alive until the texture is released (the
    /// consumer looks it up by ID when it gets to the command; a freed ID may name another
    /// surface by then). A consumer that has stopped never gets to the command: its use
    /// stays taken (the device is dead).
    ImportSurface {
        luma: u32,
        chroma: u32,
        format: u32,
        width: u32,
        height: u32,
        surface: u32,
    },
    /// Protocol 1.10: a hint that draws will use the pipeline `state` describes (D3D12
    /// CreateGraphicsPipelineState: shaders, layout and fixed-function state are known at
    /// creation). `topology` is a representative D3D11 topology of the PSO's topology type,
    /// `rt_formats` / `depth_format` / `sample_count` the PSO's attachment formats. The
    /// consumer may build the pipeline ahead (off its own thread) or ignore the hint; it
    /// changes no state and never fails the stream.
    PrewarmPipeline { state: PipelineState },
    /// Protocol 1.10: as [`Ext::PrewarmPipeline`] for compute shader `shader`
    /// (D3D12 CreateComputePipelineState).
    PrewarmCompute { shader: u32 },
    /// Protocol 1.11: the shader resource view `CreateView` makes next with id `view` reads
    /// its components through `swizzle` (D3D12 `Shader4ComponentMapping`): per output
    /// component red, green, blue, alpha, one of [`swizzle`] (0-3 a component of the texel,
    /// 4 zero, 5 one). Applies to that one `CreateView` (a texture view; buffers ignore it);
    /// a consumer that ignores it (or a 1.10 one) reads the identity.
    ViewSwizzle { view: u32, swizzle: [u8; 4] },
    /// Protocol 1.12: heap `id` of `size` bytes (D3D12 `CreateHeap` of a default heap) that
    /// resources are placed in ([`Ext::Place`]), aliasing where their bytes overlap. One kind
    /// of resource per heap (resource heap tier 1): buffers (`textures` false) or textures.
    /// Destroyed by `Cmd::Destroy` (resources placed in it keep its memory alive).
    CreateHeap { id: u32, size: u64, textures: bool },
    /// Protocol 1.12: the `CreateBuffer` or `CreateTexture*` that makes `resource` next is
    /// placed at `offset` of heap `heap`, where the producer reserved `size` bytes for it.
    /// A consumer that cannot place it there (unknown heap, wrong kind, Metal's size or
    /// alignment not fitting the reservation) gives it storage of its own, as before 1.12.
    Place {
        resource: u32,
        heap: u32,
        offset: u64,
        size: u64,
    },
    /// Protocol 1.15: the contents of `id` (a texture: every subresource; or a render
    /// target / depth-stencil view: what it views) are undefined from here on (D3D11
    /// `DiscardResource` / `DiscardView`, D3D12 `DiscardResource`). A hint: a consumer may
    /// skip storing a pass's attachment it discards and loading one the next pass would
    /// load; ignoring it (or a 1.14 consumer) keeps the contents, which is always valid.
    /// Never inside a pass that attaches what it discards (the producer ends that pass
    /// first).
    Discard { id: u32 },
    /// 1.16: copies texels from buffer `src` into box `dst_box` of texture `dst`'s
    /// `dst_subresource`, in queue order (Direct3D 12 CopyTextureRegion from a buffer
    /// footprint): the rows start at byte `offset` of the buffer, `row_pitch` bytes apart
    /// (block rows for block-compressed formats), slices `depth_pitch` apart. The bytes are
    /// the texture format's own (D3D layout); the consumer reads them when the copy runs
    /// on the GPU, so a buffer over producer memory (`BufferMemory`) is copied without a
    /// CPU copy. Outside passes, like the other transfers.
    CopyBufferToTexture {
        dst: u32,
        dst_subresource: u32,
        dst_box: Box3,
        src: u32,
        offset: u64,
        row_pitch: u32,
        depth_pitch: u32,
    },
    /// 1.17: a hint that the next pass to begin (`BeginPass`) attaches multisampled
    /// texture `src` and that, after it, the stream's next command touching any resource
    /// is `ResolveSubresource` of `src` into `dst`'s `dst_subresource` (only draws and
    /// state between). A consumer may resolve `src` into `dst` as that pass ends (Metal
    /// resolve attachments) and then skip the copy. Void at the next `BeginPass` after the
    /// one it names and at any `ResolveSubresource`; ignoring it is always valid.
    ResolveHint {
        src: u32,
        dst: u32,
        dst_subresource: u32,
    },
    /// The depth bounds test of later draws (D3D12 OMSetDepthBounds with a pipeline's
    /// DepthBoundsTestEnable): a fragment whose **stored** depth lies outside `min..=max` is
    /// discarded. (0, 1) turns the test off, the consumer's state at start and at every
    /// BeginPass (the producer sends it again per pass). Draw state of the open pass; it ends
    /// no pass and flushes no held clear. The decoder refuses NaN, a bound outside [0, 1] and min > max
    /// (the producer resolves D3D12's NaN, clamping and inverted ranges itself). Sent only to
    /// a consumer whose hello carries `hello_flags::DEPTH_BOUNDS`.
    DepthBounds { min: f32, max: f32 },
    /// 1.38: the bytes vertex buffer slots `start_slot..` may read
    /// from their binding offset (D3D12 D3D12_VERTEX_BUFFER_VIEW::SizeInBytes; `u32::MAX`: up to
    /// the buffer's end, as every SetVertexBuffers leaves its slots). A draw reading past it reads
    /// 0 there, as past the buffer's end. Binding state of the open pass, like SetVertexBuffers
    /// (send it after the SetVertexBuffers of its slots); it ends no pass and flushes no held
    /// clear. Sent only to a consumer of minor [`MINOR_VB_SIZES`] or later.
    VertexBufferSizes {
        start_slot: u32,
        sizes: List<'a, u32>,
    },
    /// 1.18: the append / consume counter of buffer UAV `view` is the 4 bytes at byte
    /// `offset` of buffer `buffer` (D3D12's counter resource and CounterOffsetInBytes), not
    /// a hidden one: shaders' IncrementCounter / DecrementCounter / Append / Consume update it
    /// on the GPU and the app reads, copies and resets it like any buffer contents. `offset`
    /// is a multiple of 4 and `offset + 4` at most the buffer's size (checked by the
    /// consumer). Sent once after the view's creation; buffer 0 detaches.
    UavCounter { view: u32, buffer: u32, offset: u32 },
    /// 1.19: creates descriptor heap `id` of `count` records (CBV/SRV/UAV, or samplers
    /// with `samplers`), all null; `count` 0 destroys it. Shaders read heap ranges through
    /// it (d3d12.md 12.18-12.19); the consumer holds a reference to whatever a record names.
    DescriptorHeap { id: u32, count: u32, samplers: bool },
    /// 1.19: records `first..` of heap `heap`, four words each (`heap_record`): kind, object
    /// id, byte offset, byte size. Applied in stream order; `first + records` must fit the
    /// heap (checked by the consumer), unknown objects become null records.
    HeapWrite {
        heap: u32,
        first: u32,
        entries: List<'a, u32>,
    },
    /// 1.19: what shader stage `stage` reads its heap ranges through (slot-map entries with
    /// `slotmap::HEAP_TABLE`): CBV/SRV/UAV heap `res` and sampler heap `smp` (0: none), and
    /// the record index each heap table `t` starts at (`bases[t]`, at most
    /// [`limits::HEAP_TABLES`]). Draw state like a slot binding; a draw whose shader reads a
    /// heap range without a heap of that kind reads null records. The hull and domain
    /// stages take heap tables from 1.20 on (a 1.19 producer never sends them).
    HeapTables {
        stage: ShaderStage,
        res: u32,
        smp: u32,
        bases: List<'a, u32>,
    },
    /// Reserved textures (minor [`crate::tiles::MINOR`]; sent only to a consumer whose hello
    /// has [`crate::hello_flags::PLACEMENT_SPARSE`]): tile memory `id` of `size` bytes (a
    /// D3D12 heap's, named at the first UpdateTileMappings that maps from it), in whole
    /// 64 KiB tiles. `heap`: the [`Ext::CreateHeap`] object of the same D3D12 heap (0: none);
    /// a consumer that gave that heap memory maps from it instead of allocating again.
    /// Destroyed by `Cmd::Destroy` (textures mapping it keep its memory).
    TilePool { id: u32, size: u64, heap: u32 },
    /// The `CreateTexture2D` that makes `resource` next is a reserved texture: no memory
    /// until [`Ext::TileMappings`] maps it, in D3D12 tiles of `tile_w` x `tile_h` texels.
    /// Mips from `packed_mip` on are D3D12's packed tail, which the consumer backs itself and
    /// keeps resident (`packed_mip` = the mip count: none packed). A consumer that cannot
    /// make it sparse gives it full storage (reading unmapped tiles is undefined in tier 1).
    ReserveTexture {
        resource: u32,
        tile_w: u32,
        tile_h: u32,
        packed_mip: u32,
    },
    /// Maps runs of reserved texture `resource`'s tiles to tiles of pool `pool` in queue
    /// order (D3D12 UpdateTileMappings / CopyTileMappings): later work sees the new mappings,
    /// earlier work the old ones. `pool` 0: every run unmaps (`heap_tile`
    /// [`TileRun::UNMAPPED`]); otherwise none does.
    TileMappings {
        resource: u32,
        pool: u32,
        runs: List<'a, TileRun>,
    },
    /// 1.20: the hull and domain shaders of later draws (0, 0 = none; HSSetShader /
    /// DSSetShader, a D3D12 pipeline's HS / DS). Pass state like `SetGeometryShader`. Draws
    /// with both bound (a patch-list topology) run tessellated; their resources are the
    /// [`ShaderStage::Hull`] / [`ShaderStage::Domain`] bindings.
    SetTessShaders { hs: u32, ds: u32 },
    /// 1.22: upscale `color` into `output` with MetalFX (docs/designs/metalfx-upscale.md).
    /// `context` names the front end's upscaler (an FFX context, an NGX feature): temporal
    /// history is kept per context, and `Destroy` of the id drops it (ids come from the
    /// object namespace). `depth`, `motion`, `exposure` (1x1, any float format) and `reactive`
    /// are textures (0 = none; temporal needs depth and motion). Outside passes.
    Upscale {
        context: u32,
        color: u32,
        depth: u32,
        motion: u32,
        exposure: u32,
        reactive: u32,
        output: u32,
        params: UpscaleParams,
    },
    /// 1.22: texture `id` can be opened by the other consumers of this process under `key`
    /// ([`Ext::OpenSharedTexture`]) while any of them holds it: D3D11 shared resources
    /// (D3D11_RESOURCE_MISC_SHARED / SHARED_KEYEDMUTEX, GetSharedHandle) between two
    /// devices of one process, e.g. Direct2D on a Direct3D 10.1 device drawing into a
    /// Direct3D 11 device's texture. `key` is the producer's, unique in the process; a
    /// second share of the same key replaces the first. Consumers in another process (the
    /// GPU process) refuse it.
    ShareTexture { id: u32, key: u64 },
    /// 1.22: new object `id` is the texture shared under `key` ([`Ext::ShareTexture`]):
    /// the same GPU memory, no copy. Ordering between the two consumers' work is the
    /// producers' (a keyed mutex: the opener waits for the sharer's fence).
    OpenSharedTexture { id: u32, key: u64 },
    /// [`crate::MINOR_TIMESTAMPS`] (VMMATE_GPU_TIMESTAMPS, docs/designs/gpu-timestamps.md).
    /// `kind` [`timestamp::GPU`]: the GPU writes its clock (8 bytes, little-endian ticks of the
    /// frequency a CLOCK answer reports) at which the work before this command completed into
    /// buffer `target` at byte `offset`, in queue order, before the next `Fence` signals.
    /// The consumer takes the nearest stage boundary of its encoders (end of the open encoder
    /// with work, else the end of the last one, else the start of the next one); it may write
    /// [`timestamp::DROPPED`] when it cannot sample. `kind` [`timestamp::GPU_REPEAT`]: the same,
    /// except that an unsampled one gets the value of the command buffer's previous sampled
    /// timestamp (else the buffer keeps its contents): for destinations the GPU copies on, where
    /// no CPU fallback can act. `kind`
    /// [`timestamp::CLOCK`]: the consumer writes [`timestamp::CLOCK_WORDS`] words to the upload
    /// heap at `offset` when it reaches the record (no GPU wait; `target` is the tag the last
    /// word echoes, [`timestamp::clock_words`]). `offset` is a multiple of 8. Inside or
    /// outside passes; it ends no pass and touches no attachment.
    Timestamp { kind: u32, target: u32, offset: u64 },
    /// `crate::MINOR_OCCLUSION`: occlusion queries counted by the GPU ([`crate::occlusion`];
    /// docs/designs/gpu-occlusion.md). Begin and End anywhere in the stream, Copy outside passes.
    Occlusion(crate::occlusion::Occlusion),
    /// [`MINOR_GAMMA`]: the gamma ramp window `hwnd`'s Presents are shown through from now on
    /// (a fullscreen swap chain's D3D9 SetGammaRamp / DXGI SetGammaControl; the producer
    /// decides when one applies): `ramp` is [`gamma::WORDS`] words ([`gamma::pack`]), or
    /// empty to show them unchanged again. Outside passes; docs/designs/gamma-ramps.md.
    GammaRamp { hwnd: u64, ramp: List<'a, u32> },
    /// [`crate::hdr::MINOR`]: how window `hwnd`'s Presents are encoded from now on (a DXGI swap
    /// chain's SetColorSpace1 and SetHDRMetaData): `space` a [`crate::hdr::Space`] on the wire,
    /// `meta` the HDR10 metadata ([`crate::hdr::META_WORDS`] words, [`crate::hdr::Hdr10::pack`]) or
    /// empty for none. Space 0 (SDR) puts the window back on today's path. Outside passes;
    /// docs/designs/hdr-edr.md.
    HdrOutput {
        hwnd: u64,
        space: u32,
        meta: List<'a, u32>,
    },
    /// `crate::asyncq::MINOR` (docs/designs/d3d12-async-compute.md): the commands after it belong to
    /// lane `lane & !asyncq::LANE_EAGER` (0: direct, 1: a D3D12 compute queue's work, encoded on a
    /// second Metal queue) until the next one; `asyncq::LANE_EAGER` asks for the segment to be
    /// committed as soon as it ends. Outside passes. The decoder refuses a lane that does not exist.
    QueueLane { lane: u8 },
    /// Lane `lane`'s work so far is its signal point `point` (1, 2, ... per lane, in stream order).
    LaneSignal { lane: u8, point: u64 },
    /// Lane `lane`'s later work waits (on the GPU, bounded) until lane `on` completed its point
    /// `point`, a point already sent. The decoder refuses `on == lane`, a lane that does not exist
    /// and point 0.
    LaneWait { lane: u8, on: u8, point: u64 },
    /// 1.39 (docs/designs/d3d12-mtl4.md §5.3): D3D12 command list `list` of command
    /// allocator `alloc` was closed at `generation` with `n_cmds` Cmd12 records
    /// (`crate::cmd12`) in `ranges`, producer memory the consumer reads in place (copy, then
    /// validate) until it acknowledges the allocator's next [`Ext::AllocReset`]. Every object the
    /// records name was created by an earlier record. It changes no pass state, so it may arrive
    /// between any two records (the recording thread sends it while a replay is running).
    /// `flags`: [`list_flags`]. `word` (8-aligned, live as long as the device; 0 = none): the
    /// consumer stores the list's verdict there (u64, Release; [`verdict`]). `device` (same
    /// rules): the device's word, where the consumer stores [`verdict::DEVICE_OFF`] once it
    /// runs no more native lists on this device.
    ListClosed {
        list: u32,
        generation: u32,
        alloc: u32,
        n_cmds: u32,
        flags: u32,
        word: u64,
        device: u64,
        ranges: List<'a, ArenaRange>,
    },
    /// 1.39: ExecuteCommandLists of `lists`, in order, on a queue of `queue` =
    /// D3D12_COMMAND_LIST_TYPE (0 direct, 2 compute, 3 copy). A list whose generation is not
    /// the one of its latest `ListClosed` runs nothing (stale, counted).
    Execute12 {
        queue: u32,
        lists: List<'a, ListRef>,
    },
    /// 1.39: command allocator `alloc` was reset (or released) at `epoch` (1, 2, ... per
    /// allocator). Once no list closed before this record is read any more, the consumer stores
    /// `epoch` (u64, Release) at producer address `ack` (8-aligned, live as long as the
    /// device; 0 = no acknowledgement) and the producer may reuse those arena pages. The
    /// consumer never blocks on it.
    AllocReset { alloc: u32, epoch: u64, ack: u64 },
    /// 1.39: root signature `id` for the root-signature binding model: its root record is
    /// `size` bytes; `flags` = D3D12_ROOT_SIGNATURE_FLAGS.
    RootSig12 {
        id: u32,
        flags: u32,
        size: u32,
        params: List<'a, RootParam12>,
        ranges: List<'a, RootRange12>,
        samplers: List<'a, StaticSampler12>,
    },
    /// 1.39: pipeline state `id` (an executor id of its own) for native lists. `word`
    /// (8-aligned, live as long as the device; 0 = none): the consumer stores
    /// [`verdict::pso`] there (u64, Release) once the build is ready or refused.
    Pso12 { id: u32, word: u64, desc: Pso12Desc },
    /// 1.39: D3D12 GPU virtual addresses `va..va + len` are bytes `offset..` of buffer
    /// `buffer` (registered at creation and again after a `BufferMemory` switch; the newest
    /// placement of an address wins; `len` 0 removes the buffer's ranges). `flags`:
    /// [`va12_flags`].
    Va12 {
        va: u64,
        len: u64,
        buffer: u32,
        offset: u64,
        flags: u32,
    },
    /// 1.40 ([`crate::MINOR_PERSIST_PASS`]): switches pass binding persistence.
    /// Must appear outside a render pass. Always resets the consumer's graphics pass bindings
    /// to empty (same as a legacy `BeginPass`) and sets whether subsequent `BeginPass` records
    /// keep graphics bindings (`persist = true`) or reset them (`persist = false`).
    /// When `persist = true`, unbound `ClearRenderTargetView` / `ClearDepthStencilView` and
    /// `Ext::Discard` may also appear inside an open pass without ending it.
    PersistPass { persist: bool },
    /// 1.41 ([`crate::MINOR_CB_RANGE_SIZE`]): marks `buffer` as a sub-allocated
    /// dynamic constant-buffer slab. Subsequent `Cmd::SetConstantBuffer` bindings targeting
    /// `buffer` with `size > 0` treat `size` as the strict readable byte bound (reads past
    /// `offset + size` return zero, never neighbouring slab slices). Non-slab buffers are
    /// unaffected. May appear inside or outside a pass.
    CbSlab { buffer: u32 },
}

wire_struct!(
    /// [`Ext::TileMappings`]: `w` tiles along X from tile (`x`, `y`) of mip `level` of array
    /// slice `slice`, in D3D12 tiles, mapped to consecutive pool tiles from `heap_tile` (64 KiB
    /// tiles), or unmapped ([`TileRun::UNMAPPED`]).
    TileRun { level: u32, slice: u32, x: u32, y: u32, w: u32, heap_tile: u32 }
);

wire_struct!(
    /// [`Ext::ListClosed`]: `len` bytes of Cmd12 records at producer address `addr` (both
    /// multiples of 4; a record never spans two ranges).
    ArenaRange { addr: u64, len: u32 }
);

/// [`Ext::Va12`] flags.
pub mod va12_flags {
    /// The GPU never writes the buffer (a D3D12 upload heap, GENERIC_READ only): CPU reads of it
    /// need not wait for native lists that may still be running.
    pub const GPU_READ_ONLY: u32 = 1;
    pub const ALL: u32 = GPU_READ_ONLY;
}

/// [`Ext::ListClosed`] flags.
pub mod list_flags {
    /// Check only: the consumer validates the list (no GPU work) and stores the verdict; the
    /// producer replays it, and an `Execute12` naming this close is stale.
    pub const CHECK: u32 = 1;
    pub const ALL: u32 = CHECK;
}

/// What the consumer stores in an [`Ext::ListClosed`] or [`Ext::Pso12`] word (replay
/// fallback). Each value carries its owner's id, so a word reused by another list or pipeline
/// never reads the previous owner's value.
pub mod verdict {
    /// The list passed its check.
    pub const CHECK_OK: u8 = 1;
    /// The list failed its check: it replays.
    pub const CHECK_FAIL: u8 = 2;
    /// The check could not finish (a pipeline it binds is still building): check again.
    pub const CHECK_PENDING: u8 = 3;
    /// An `Execute12` of the list at this generation committed nothing of it.
    pub const FAILED: u8 = 4;

    /// The device word: native lists are off on this device (every list replays from now on).
    pub const DEVICE_OFF: u64 = 1;

    /// A pipeline's build is ready.
    pub const PSO_READY: u8 = 1;
    /// A pipeline the consumer will not draw with (its build failed, or its kind is off).
    pub const PSO_REFUSED: u8 = 2;

    /// List `list`'s verdict `code` at `generation` (its low 24 bits).
    pub fn list(list: u32, generation: u32, code: u8) -> u64 {
        (u64::from(list) << 32) | (u64::from(generation & 0xff_ffff) << 8) | u64::from(code)
    }

    /// The verdict code a word holds for `list` at `generation` (None: none, or another's).
    pub fn list_code(word: u64, list: u32, generation: u32) -> Option<u8> {
        (word >> 32 == u64::from(list)
            && (word >> 8) & 0xff_ffff == u64::from(generation & 0xff_ffff))
        .then_some(word as u8)
        .filter(|&c| c != 0)
    }

    /// The latest verdict a word holds for `list` (its generation's low 24 bits, the code).
    pub fn list_latest(word: u64, list: u32) -> Option<(u32, u8)> {
        (word >> 32 == u64::from(list) && word as u8 != 0)
            .then_some((((word >> 8) & 0xff_ffff) as u32, word as u8))
    }

    /// Pipeline `id`'s state.
    pub fn pso(id: u32, state: u8) -> u64 {
        (u64::from(id) << 32) | u64::from(state)
    }

    /// The state a word holds for pipeline `id` (0: none yet, or another's).
    pub fn pso_state(word: u64, id: u32) -> u8 {
        if word >> 32 == u64::from(id) {
            word as u8
        } else {
            0
        }
    }
}

/// Whether an [`Ext::ListClosed`] range is valid: non-empty, 4-aligned, at most one arena page
/// (64 KiB), not wrapping. The decoder's rule; the producer checks it before sending.
pub fn arena_range_ok(g: &ArenaRange) -> bool {
    g.len != 0
        && g.len <= limits::ARENA_RANGE_BYTES
        && g.addr.is_multiple_of(4)
        && g.len.is_multiple_of(4)
        && g.addr.checked_add(u64::from(g.len)).is_some()
}

/// Whether an [`Ext::RootSig12`] is valid: the record fits [`limits::ROOT_RECORD`], each
/// parameter is 8-aligned inside it with a known kind and visibility and its table inside the
/// signature's `n_ranges` ranges, each range class and sampler visibility is known. The
/// decoder's rule; the producer checks it before sending.
pub fn root_sig12_ok(
    size: u32,
    n_ranges: u32,
    mut params: impl Iterator<Item = RootParam12>,
    mut ranges: impl Iterator<Item = RootRange12>,
    mut samplers: impl Iterator<Item = StaticSampler12>,
) -> bool {
    let param_ok = |p: RootParam12| {
        let bytes = match p.kind {
            0 => p.num.checked_mul(4),
            1..=4 => Some(8),
            _ => None,
        };
        let table_ok = p.kind != 4 || p.first.checked_add(p.num).is_some_and(|e| e <= n_ranges);
        p.visibility <= 7
            && p.offset.is_multiple_of(8)
            && table_ok
            && bytes
                .and_then(|b| p.offset.checked_add(b))
                .is_some_and(|e| e <= size)
    };
    size <= limits::ROOT_RECORD
        && params.all(param_ok)
        && ranges.all(|g| g.class <= 3)
        && samplers.all(|s| s.visibility <= 7)
}

wire_struct!(
    /// [`Ext::Execute12`]: a closed list and the generation it was closed at.
    ListRef { list: u32, generation: u32 }
);

wire_struct!(
    /// A [`Ext::RootSig12`] parameter, in root-signature order. `kind`: 0 root constants
    /// (`num` dwords at register `reg`, space `space`), 1 root CBV, 2 root SRV, 3 root UAV
    /// (`reg`, `space`), 4 descriptor table (`num` ranges from `first` of the signature's
    /// ranges). `visibility`: D3D12_SHADER_VISIBILITY. `offset`: the parameter's byte offset
    /// in the root record (8-aligned; constants 4 bytes each, views a u64 address, a table a
    /// u32 heap index in an 8-byte slot: vmmate-d3d12 `rootpack`).
    RootParam12 { kind: u32, visibility: u32, offset: u32, reg: u32, space: u32, first: u32, num: u32 }
);

wire_struct!(
    /// A descriptor range of a [`RootParam12`] table. `class`: D3D12_DESCRIPTOR_RANGE_TYPE (0
    /// SRV, 1 UAV, 2 CBV, 3 sampler); `count` u32::MAX = unbounded; `table_offset`: descriptors
    /// from the table start (APPEND already resolved); `flags`: D3D12_DESCRIPTOR_RANGE_FLAGS.
    RootRange12 { class: u32, base: u32, count: u32, space: u32, table_offset: u32, flags: u32 }
);

wire_struct!(
    /// A root signature's static sampler (D3D12_STATIC_SAMPLER_DESC; `comparison` =
    /// D3D12_COMPARISON_FUNC, `border_color` = D3D12_STATIC_BORDER_COLOR).
    StaticSampler12 {
        filter: u32, address_u: u32, address_v: u32, address_w: u32, mip_lod_bias: f32,
        max_anisotropy: u32, comparison: u32, border_color: u32, min_lod: f32, max_lod: f32,
        reg: u32, space: u32, visibility: u32,
    }
);

wire_struct!(
    /// [`Ext::Pso12`]: a D3D12 pipeline state on the root-signature binding model. `kind`: 0
    /// graphics, 1 compute, 2 mesh. `shaders`: executor shader ids (0 = none) in the order
    /// vertex, hull, domain, geometry, pixel, compute, amplification, mesh. The state objects
    /// are the executor's (D3D11-shaped) ones the device created for the PSO; `topology` =
    /// D3D12_PRIMITIVE_TOPOLOGY_TYPE; `strip_cut` = D3D12_INDEX_BUFFER_STRIP_CUT_VALUE; `flags`
    /// bit 0: depth bounds test enabled.
    Pso12Desc {
        root_sig: u32, kind: u32, shaders: [u32; 8], input_layout: u32, blend: u32, raster: u32,
        depth: u32, sample_mask: u32, topology: u32, rtv_count: u32, rtv_formats: [u32; 8],
        dsv_format: u32, samples: u32, quality: u32, strip_cut: u32, flags: u32,
    }
);

impl TileRun {
    /// `heap_tile` of a run that unmaps.
    pub const UNMAPPED: u32 = u32::MAX;
    /// D3D12_TILED_RESOURCE_TILE_SIZE_IN_BYTES: a pool tile.
    pub const TILE_BYTES: u64 = 65536;
}

/// [`UpscaleParams::flags`].
pub mod upscale_flags {
    /// Discard the accumulated history (camera cut, first frame).
    pub const RESET: u32 = 1 << 0;
    /// Depth 0 is far (reversed Z).
    pub const DEPTH_REVERSED: u32 = 1 << 1;
    /// MetalFX computes the exposure itself (`exposure` ignored).
    pub const AUTO_EXPOSURE: u32 = 1 << 2;
    /// Linear color above 1 (HDR): the spatial fallback filters in HDR mode.
    pub const HDR: u32 = 1 << 3;
    /// Motion vectors at output resolution.
    pub const MOTION_OUTPUT_RES: u32 = 1 << 4;
    /// Motion vectors include the jitter.
    pub const MOTION_JITTERED: u32 = 1 << 5;
    /// Render sizes vary per frame (dynamic resolution) up to the input textures' size.
    pub const DYNAMIC: u32 = 1 << 6;
    pub const ALL: u32 = (1 << 7) - 1;
}

/// [`UpscaleParams::kind`].
pub mod upscale_kind {
    pub const SPATIAL: u32 = 0;
    pub const TEMPORAL: u32 = 1;
}

/// The protocol minor that adds [`Ext::GammaRamp`] (GR1).
pub const MINOR_GAMMA: u16 = 28;

/// The protocol minor that adds [`Ext::VertexBufferSizes`] (numbered by train
/// 126).
pub const MINOR_VB_SIZES: u16 = 38;

/// [`Ext::GammaRamp`]: entries of a ramp (red, green, blue x 256, D3DGAMMARAMP's layout) and
/// the words they travel in (two little-endian u16 per word).
pub mod gamma {
    pub const ENTRIES: usize = 768;
    pub const WORDS: u32 = 384;
    /// Windows with a ramp the executor keeps, and the recorder remembers as sent: one more
    /// drops the oldest on both sides (a window gone without a clear), so the two stay in step.
    pub const WINDOWS: usize = 64;

    /// `ramp` packed for the wire.
    pub fn pack(ramp: &[u16; ENTRIES]) -> [u32; WORDS as usize] {
        let mut w = [0u32; WORDS as usize];
        for (i, v) in w.iter_mut().enumerate() {
            *v = u32::from(ramp[2 * i]) | (u32::from(ramp[2 * i + 1]) << 16);
        }
        w
    }

    /// The ramp in `words` (None unless exactly [`WORDS`]).
    pub fn unpack(words: &crate::List<'_, u32>) -> Option<[u16; ENTRIES]> {
        if words.len() != WORDS as usize {
            return None;
        }
        let mut r = [0u16; ENTRIES];
        for (i, v) in words.iter().enumerate() {
            r[2 * i] = v as u16;
            r[2 * i + 1] = (v >> 16) as u16;
        }
        Some(r)
    }
}

/// [`Cmd::Present`] `flags`: the producer's DXGI present flags (bits 0-9) plus, in bits
/// 24-25, how an image of another size than the window's client is shown
/// (docs/designs/display-modes.md). Older executors ignore `flags`; 0 there is the 1:1 copy
/// every older producer gets.
pub mod present_flags {
    pub const SCALE_SHIFT: u32 = 24;
    pub const SCALE_MASK: u32 = 3 << SCALE_SHIFT;
    /// 1:1 at the client's top left (DXGI_SCALING_NONE, and what flags without these bits mean).
    pub const SCALE_NONE: u32 = 0;
    /// Stretched over the whole client (DXGI_SCALING_STRETCH, D3D9 without a dest rect).
    pub const SCALE_STRETCH: u32 = 1;
    /// Fitted into the client, aspect kept, black bars (DXGI_SCALING_ASPECT_RATIO_STRETCH).
    pub const SCALE_ASPECT: u32 = 2;

    /// `flags` with the scaling `mode` (SCALE_*) set.
    pub const fn with_scaling(flags: u32, mode: u32) -> u32 {
        (flags & !SCALE_MASK) | ((mode << SCALE_SHIFT) & SCALE_MASK)
    }

    /// The scaling mode of `flags` (an unknown value is SCALE_NONE).
    pub const fn scaling(flags: u32) -> u32 {
        match (flags & SCALE_MASK) >> SCALE_SHIFT {
            SCALE_STRETCH => SCALE_STRETCH,
            SCALE_ASPECT => SCALE_ASPECT,
            _ => SCALE_NONE,
        }
    }

    /// Bits 26-27: how the swap chain's buffers take turns, which lets the executor show the
    /// presented texture itself instead of a copy (docs/designs/present-zerocopy.md). Older
    /// executors ignore them; 0 (every older producer) is the copy.
    pub const FLIP_SHIFT: u32 = 26;
    pub const FLIP_MASK: u32 = 3 << FLIP_SHIFT;
    /// One image the app may write again right after the Present: copied.
    pub const FLIP_NONE: u32 = 0;
    /// A FLIP_DISCARD swap chain of 2+ buffers whose buffer 0 is one texture the app renders
    /// into every frame (D3D11/D3D10: DXGI renames it at each Present): the executor may
    /// put another texture behind the presented one's id.
    pub const FLIP_RENAME: u32 = 1;
    /// A flip-model swap chain of 2+ distinct textures used in turn (D3D12): the presented one
    /// is written again only once it is the current back buffer again.
    pub const FLIP_DISTINCT: u32 = 2;
    /// A blt-model DISCARD swap chain (any buffer count): only buffer 0, whose contents are
    /// undefined after a Present, so it may be renamed as FLIP_RENAME (`VMMATE_PRESENT_ZEROCOPY=2`:
    /// apps that rely on the contents anyway keep the copy with =1).
    pub const FLIP_DISCARD_BLT: u32 = 3;

    /// `flags` with the buffer model `mode` (FLIP_*) set.
    pub const fn with_flip(flags: u32, mode: u32) -> u32 {
        (flags & !FLIP_MASK) | ((mode << FLIP_SHIFT) & FLIP_MASK)
    }

    /// The buffer model of `flags` (an unknown value is FLIP_NONE).
    pub const fn flip(flags: u32) -> u32 {
        match (flags & FLIP_MASK) >> FLIP_SHIFT {
            FLIP_RENAME => FLIP_RENAME,
            FLIP_DISTINCT => FLIP_DISTINCT,
            FLIP_DISCARD_BLT => FLIP_DISCARD_BLT,
            _ => FLIP_NONE,
        }
    }

    /// DXGI_SWAP_EFFECT values (DXGI's own numbers) [`model`] reads.
    pub const EFFECT_DISCARD: u32 = 0;
    pub const EFFECT_SEQUENTIAL: u32 = 1;
    pub const EFFECT_FLIP_SEQUENTIAL: u32 = 3;
    pub const EFFECT_FLIP_DISCARD: u32 = 4;

    /// The buffer model (FLIP_*) of a swap chain's Presents: D3D12's (`d12`) buffers are
    /// distinct textures; a `copied` one (composition, or dirty rectangles presented) or one
    /// whose buffers 1.. were handed out (`!only_buffer0`) keeps the copy; a FLIP_DISCARD one
    /// of 2+ buffers renames buffer 0 at each Present, and a blt DISCARD one's contents are
    /// undefined after it. FLIP_SEQUENTIAL promises each buffer's contents in BufferCount order
    /// (an app may redraw part of it): copied.
    pub const fn model(
        d12: bool,
        copied: bool,
        only_buffer0: bool,
        effect: u32,
        count: u32,
    ) -> u32 {
        if d12 {
            return FLIP_DISTINCT;
        }
        if copied || !only_buffer0 {
            return FLIP_NONE;
        }
        match effect {
            EFFECT_FLIP_DISCARD if count >= 2 => FLIP_RENAME,
            EFFECT_DISCARD => FLIP_DISCARD_BLT,
            _ => FLIP_NONE,
        }
    }

    /// What a D3D11/D3D10 window swap chain's buffer model depends on besides its description,
    /// kept alike by both of its producers (vmmate-d3d's com.rs and the WoW64 provider
    /// vmmate-d3d-ndll), so their Presents carry the same FLIP_* bits ([`parity`]).
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct Turns {
        partial: bool,
        extra: bool,
    }

    impl Turns {
        /// A Present is recorded; `dirty`: with dirty rectangles. From then on buffer 0 keeps
        /// one texture (the app redraws only what changed), across ResizeBuffers too.
        pub fn present(&mut self, dirty: bool) {
            self.partial |= dirty;
        }

        /// GetBuffer(i) hands out buffer i (1..: a sequential swap chain's other buffers).
        pub fn get_buffer(&mut self, i: u32) {
            self.extra |= i > 0;
        }

        /// ResizeBuffers replaced the buffers: none of 1.. is handed out.
        pub fn resize(&mut self) {
            self.extra = false;
        }

        /// [`model`] of a swap chain in this state (`composition`: one without a window).
        pub const fn model(self, d12: bool, composition: bool, effect: u32, count: u32) -> u32 {
            model(d12, composition || self.partial, !self.extra, effect, count)
        }
    }

    /// The FLIP_* parity cases: scripts of swap-chain calls with the buffer model each Present
    /// must carry, replayed against [`Turns`] (this crate's tests), through the WoW64 provider's
    /// swap chain (vmmate-d3d-ndll swapchain_tests) and through com.rs's under Wine
    /// (vmmate-d3d com/flipmodel_tests), so the two producers cannot drift apart again.
    #[doc(hidden)]
    pub mod parity {
        use super::*;

        pub enum Call {
            /// Present(0, 0); the FLIP_* it carries.
            Present(u32),
            /// Present1 with one dirty rectangle (2, 3)-(10, 12) of a 64x32 buffer; its FLIP_*.
            Dirty(u32),
            /// GetBuffer(i); whether it succeeds.
            GetBuffer(u32, bool),
            /// ResizeBuffers(0, 0, 0, UNKNOWN, 0) with no buffer held: succeeds.
            Resize,
        }

        /// (swap effect, buffer count, the calls in order) of a 64x32 window swap chain.
        pub const CASES: &[(u32, u32, &[Call])] = {
            use Call::*;
            &[
                (
                    EFFECT_FLIP_DISCARD,
                    2,
                    &[
                        Present(FLIP_RENAME),
                        Present(FLIP_RENAME),
                        Dirty(FLIP_NONE),
                        Present(FLIP_NONE),
                        Resize,
                        Present(FLIP_NONE),
                    ],
                ),
                (
                    EFFECT_FLIP_DISCARD,
                    3,
                    &[
                        GetBuffer(0, true),
                        Present(FLIP_RENAME),
                        GetBuffer(1, false),
                        Resize,
                        Present(FLIP_RENAME),
                    ],
                ),
                (
                    EFFECT_DISCARD,
                    1,
                    &[
                        Present(FLIP_DISCARD_BLT),
                        Dirty(FLIP_DISCARD_BLT),
                        Present(FLIP_DISCARD_BLT),
                    ],
                ),
                (
                    EFFECT_DISCARD,
                    2,
                    &[GetBuffer(1, false), Present(FLIP_DISCARD_BLT)],
                ),
                (
                    EFFECT_SEQUENTIAL,
                    2,
                    &[
                        Present(FLIP_NONE),
                        GetBuffer(1, true),
                        Present(FLIP_NONE),
                        Resize,
                        Dirty(FLIP_NONE),
                    ],
                ),
                (
                    EFFECT_FLIP_SEQUENTIAL,
                    2,
                    &[Present(FLIP_NONE), GetBuffer(1, true), Present(FLIP_NONE)],
                ),
            ]
        };
    }
}

/// [`Ext::HeapWrite`] record kinds (word 0 of each record).
pub mod heap_record {
    pub const NULL: u32 = 0;
    /// A shader-resource view (id); offset and size unused.
    pub const SRV: u32 = 1;
    /// An unordered-access view (id); offset and size unused.
    pub const UAV: u32 = 2;
    /// A constant buffer view: buffer id, byte offset (multiple of 256), size in bytes.
    pub const CBV: u32 = 3;
    /// A sampler state (id), sampler heaps only.
    pub const SAMPLER: u32 = 4;
    /// Words per record.
    pub const WORDS: usize = 4;
}

/// [`Ext::Timestamp`] kinds and the CLOCK answer's layout.
pub mod timestamp {
    /// A GPU timestamp into a buffer.
    pub const GPU: u32 = 0;
    /// A clock pair into the upload heap.
    pub const CLOCK: u32 = 1;
    /// A GPU timestamp whose unsampled case repeats the previous one (D3D12 heaps).
    pub const GPU_REPEAT: u32 = 2;
    /// u64 words of a CLOCK answer: GPU clock, host clock (ns of mach_continuous_time read
    /// beside it, 0 where there is none), GPU ticks per second (0: the consumer cannot sample
    /// GPU timestamps), tag (written last, with Release).
    pub const CLOCK_WORDS: usize = 4;
    /// Bytes of a CLOCK answer.
    pub const CLOCK_BYTES: u64 = (CLOCK_WORDS * 8) as u64;
    /// The frequency word while the consumer is still measuring its GPU clock's rate: ask again.
    pub const PENDING: u64 = u64::MAX;
    /// What a GPU timestamp's 8 bytes read when the consumer could not sample it (written in queue
    /// order in its place): the producer falls back to a CPU estimate.
    pub const DROPPED: u64 = u64::MAX;

    /// A CLOCK answer.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct Clock {
        pub gpu: u64,
        pub host_ns: u64,
        pub frequency: u64,
    }

    /// The tag a request with `target` (non-zero) is answered with: never 0, so a zeroed
    /// mailbox never reads as answered, and unlike the request tag of any other counter value.
    pub fn answer_tag(target: u32) -> u64 {
        0x7473_0000_0000_0000 | u64::from(target)
    }

    /// The words the consumer writes for a request with tag `target` (the tag last).
    pub fn clock_words(c: Clock, target: u32) -> [u64; CLOCK_WORDS] {
        [c.gpu, c.host_ns, c.frequency, answer_tag(target)]
    }

    /// The answer in `words` if it carries the tag of request `target`.
    pub fn read_clock(words: [u64; CLOCK_WORDS], target: u32) -> Option<Clock> {
        (words[3] == answer_tag(target)).then_some(Clock {
            gpu: words[0],
            host_ns: words[1],
            frequency: words[2],
        })
    }
}

/// [`Ext::ViewSwizzle`] component selectors.
pub mod swizzle {
    pub const RED: u8 = 0;
    pub const GREEN: u8 = 1;
    pub const BLUE: u8 = 2;
    pub const ALPHA: u8 = 3;
    pub const ZERO: u8 = 4;
    pub const ONE: u8 = 5;
    pub const IDENTITY: [u8; 4] = [RED, GREEN, BLUE, ALPHA];
}

/// Alignment of [`Ext::BufferMemory`] regions (the 16 KiB page: Metal wraps them without a
/// copy).
pub const BUFFER_MEMORY_ALIGN: u64 = 16 << 10;

impl<'a> Ext<'a> {
    pub fn opcode(&self) -> u16 {
        match self {
            Ext::CreateTexture1D { .. } => op::CREATE_TEXTURE1D,
            Ext::CreateTexture3D { .. } => op::CREATE_TEXTURE3D,
            Ext::CopyResource { .. } => op::COPY_RESOURCE,
            Ext::CopySubresourceRegion { .. } => op::COPY_SUBRESOURCE_REGION,
            Ext::ResolveSubresource { .. } => op::RESOLVE_SUBRESOURCE,
            Ext::GenerateMips { .. } => op::GENERATE_MIPS,
            Ext::Readback { .. } => op::READBACK,
            Ext::PresentRegion { .. } => op::PRESENT_REGION,
            Ext::CreateUnorderedAccessView { .. } => op::CREATE_UAV,
            Ext::SetComputeShader { .. } => op::SET_COMPUTE_SHADER,
            Ext::SetUnorderedAccessViews { .. } => op::SET_UAVS,
            Ext::Dispatch { .. } => op::DISPATCH,
            Ext::DispatchIndirect { .. } => op::DISPATCH_INDIRECT,
            Ext::DispatchMesh { .. } => op::DISPATCH_MESH,
            Ext::ClearUnorderedAccessView { .. } => op::CLEAR_UAV,
            Ext::BufferMemory { .. } => op::BUFFER_MEMORY,
            Ext::CopyStructureCount { .. } => op::COPY_STRUCTURE_COUNT,
            Ext::ReadbackMemory { .. } => op::READBACK_MEMORY,
            Ext::SetGeometryShader { .. } => op::SET_GEOMETRY_SHADER,
            Ext::CreateStreamOutput { .. } => op::CREATE_STREAM_OUTPUT,
            Ext::SetStreamOutputTargets { .. } => op::SET_SO_TARGETS,
            Ext::DrawAuto => op::DRAW_AUTO,
            Ext::DrawIndirect { .. } => op::DRAW_INDIRECT,
            Ext::DrawIndexedIndirect { .. } => op::DRAW_INDEXED_INDIRECT,
            Ext::IndirectCount { .. } => op::INDIRECT_COUNT,
            Ext::BufferVa { .. } => op::BUFFER_VA,
            Ext::IndirectCall { .. } => op::INDIRECT_CALL,
            Ext::IndirectCallEnd => op::INDIRECT_CALL_END,
            Ext::ShaderReplay => op::SHADER_REPLAY,
            Ext::ReadStreamOutputStatistics { .. } => op::READ_SO_STATISTICS,
            Ext::SetStreamOutputTargets12 { .. } => op::SET_SO_TARGETS12,
            Ext::StreamOutputQuery { .. } => op::SO_QUERY,
            Ext::ResolveStreamOutputQueries { .. } => op::RESOLVE_SO_QUERIES,
            Ext::ImportSurface { .. } => op::IMPORT_SURFACE,
            Ext::PrewarmPipeline { .. } => op::PREWARM_PIPELINE,
            Ext::PrewarmCompute { .. } => op::PREWARM_COMPUTE,
            Ext::ViewSwizzle { .. } => op::VIEW_SWIZZLE,
            Ext::CreateHeap { .. } => op::CREATE_HEAP,
            Ext::Place { .. } => op::PLACE,
            Ext::Discard { .. } => op::DISCARD,
            Ext::CopyBufferToTexture { .. } => op::COPY_BUFFER_TO_TEXTURE,
            Ext::ResolveHint { .. } => op::RESOLVE_HINT,
            Ext::DepthBounds { .. } => op::DEPTH_BOUNDS,
            Ext::VertexBufferSizes { .. } => op::VERTEX_BUFFER_SIZES,
            Ext::UavCounter { .. } => op::UAV_COUNTER,
            Ext::DescriptorHeap { .. } => op::DESCRIPTOR_HEAP,
            Ext::HeapWrite { .. } => op::HEAP_WRITE,
            Ext::HeapTables { .. } => op::HEAP_TABLES,
            Ext::TilePool { .. } => op::TILE_POOL,
            Ext::ReserveTexture { .. } => op::RESERVE_TEXTURE,
            Ext::TileMappings { .. } => op::TILE_MAPPINGS,
            Ext::SetTessShaders { .. } => op::SET_TESS_SHADERS,
            Ext::Upscale { .. } => op::UPSCALE,
            Ext::ShareTexture { .. } => op::SHARE_TEXTURE,
            Ext::OpenSharedTexture { .. } => op::OPEN_SHARED_TEXTURE,
            Ext::Timestamp { .. } => op::TIMESTAMP,
            Ext::Occlusion(_) => op::OCCLUSION,
            Ext::GammaRamp { .. } => op::GAMMA_RAMP,
            Ext::HdrOutput { .. } => op::HDR_OUTPUT,
            Ext::QueueLane { .. } => op::QUEUE_LANE,
            Ext::LaneSignal { .. } => op::LANE_SIGNAL,
            Ext::LaneWait { .. } => op::LANE_WAIT,
            Ext::ListClosed { .. } => op::LIST_CLOSED,
            Ext::Execute12 { .. } => op::EXECUTE12,
            Ext::AllocReset { .. } => op::ALLOC_RESET,
            Ext::RootSig12 { .. } => op::ROOT_SIG12,
            Ext::Pso12 { .. } => op::PSO12,
            Ext::Va12 { .. } => op::VA12,
            Ext::PersistPass { .. } => op::PERSIST_PASS,
            Ext::CbSlab { .. } => op::CB_SLAB,
        }
    }

    /// Whether `opcode` is a 1.1 command.
    pub fn is_ext(opcode: u16) -> bool {
        matches!(
            opcode,
            op::CREATE_TEXTURE1D
                | op::CREATE_TEXTURE3D
                | op::COPY_RESOURCE
                | op::COPY_SUBRESOURCE_REGION
                | op::RESOLVE_SUBRESOURCE
                | op::GENERATE_MIPS
                | op::READBACK
                | op::PRESENT_REGION
                | op::CREATE_UAV
                | op::SET_COMPUTE_SHADER
                | op::SET_UAVS
                | op::DISPATCH
                | op::DISPATCH_INDIRECT
                | op::DISPATCH_MESH
                | op::CLEAR_UAV
                | op::COPY_STRUCTURE_COUNT
                | op::BUFFER_MEMORY
                | op::READBACK_MEMORY
                | op::SET_GEOMETRY_SHADER
                | op::CREATE_STREAM_OUTPUT
                | op::SET_SO_TARGETS
                | op::DRAW_AUTO
                | op::READ_SO_STATISTICS
                | op::SET_SO_TARGETS12
                | op::SO_QUERY
                | op::RESOLVE_SO_QUERIES
                | op::IMPORT_SURFACE
                | op::PREWARM_PIPELINE
                | op::PREWARM_COMPUTE
                | op::VIEW_SWIZZLE
                | op::CREATE_HEAP
                | op::PLACE
                | op::DISCARD
                | op::COPY_BUFFER_TO_TEXTURE
                | op::RESOLVE_HINT
                | op::DEPTH_BOUNDS
                | op::VERTEX_BUFFER_SIZES
                | op::UAV_COUNTER
                | op::DESCRIPTOR_HEAP
                | op::HEAP_WRITE
                | op::HEAP_TABLES
                | op::TILE_POOL
                | op::RESERVE_TEXTURE
                | op::TILE_MAPPINGS
                | op::SET_TESS_SHADERS
                | op::UPSCALE
                | op::GAMMA_RAMP
                | op::HDR_OUTPUT
                | op::SHARE_TEXTURE
                | op::OPEN_SHARED_TEXTURE
                | op::TIMESTAMP
                | op::OCCLUSION
                | op::DRAW_INDIRECT
                | op::DRAW_INDEXED_INDIRECT
                | op::INDIRECT_COUNT
                | op::BUFFER_VA
                | op::INDIRECT_CALL
                | op::INDIRECT_CALL_END
                | op::SHADER_REPLAY
                | op::QUEUE_LANE
                | op::LANE_SIGNAL
                | op::LANE_WAIT
                | op::LIST_CLOSED
                | op::EXECUTE12
                | op::ALLOC_RESET
                | op::ROOT_SIG12
                | op::PSO12
                | op::VA12
                | op::PERSIST_PASS
                | op::CB_SLAB
        )
    }

    /// Writes the payload (no record header).
    pub fn encode_payload<S: Sink>(&self, s: &mut S) {
        match *self {
            Ext::CreateTexture1D { id, desc, init } => {
                s.u32(id);
                desc.encode(s);
                init.encode(s);
            }
            Ext::CreateTexture3D {
                id,
                desc,
                row_pitch,
                depth_pitch,
                init,
            } => {
                s.u32(id);
                desc.encode(s);
                s.u32(row_pitch);
                s.u32(depth_pitch);
                init.encode(s);
            }
            Ext::CopyResource { dst, src } => {
                s.u32(dst);
                s.u32(src);
            }
            Ext::CopySubresourceRegion {
                dst,
                dst_subresource,
                dst_x,
                dst_y,
                dst_z,
                src,
                src_subresource,
                src_box,
            } => {
                s.u32(dst);
                s.u32(dst_subresource);
                s.u32(dst_x);
                s.u32(dst_y);
                s.u32(dst_z);
                s.u32(src);
                s.u32(src_subresource);
                encode_box(s, src_box);
            }
            Ext::ResolveSubresource {
                dst,
                dst_subresource,
                src,
                src_subresource,
                format,
            } => {
                s.u32(dst);
                s.u32(dst_subresource);
                s.u32(src);
                s.u32(src_subresource);
                s.u32(format);
            }
            Ext::GenerateMips { view } => s.u32(view),
            Ext::Readback {
                resource,
                subresource,
                src_box,
                offset,
                len,
                row_pitch,
                depth_pitch,
            } => {
                s.u32(resource);
                s.u32(subresource);
                encode_box(s, src_box);
                s.u64(offset);
                s.u64(len);
                s.u32(row_pitch);
                s.u32(depth_pitch);
            }
            Ext::PresentRegion {
                left,
                top,
                right,
                bottom,
            } => {
                s.u32(left);
                s.u32(top);
                s.u32(right);
                s.u32(bottom);
            }
            Ext::CreateUnorderedAccessView { id, desc } => {
                s.u32(id);
                desc.encode(s);
            }
            Ext::SetComputeShader { shader } => s.u32(shader),
            Ext::SetGeometryShader { shader } => s.u32(shader),
            Ext::CreateStreamOutput {
                id,
                shader,
                rasterize,
                strides,
                entries,
            } => {
                s.u32(id);
                s.u32(shader);
                s.bool(rasterize);
                strides.iter().for_each(|&v| s.u32(v));
                entries.encode(s);
            }
            Ext::SetStreamOutputTargets { buffers, offsets } => {
                buffers.iter().for_each(|&v| s.u32(v));
                offsets.iter().for_each(|&v| s.u32(v));
            }
            Ext::DrawAuto => {}
            Ext::DrawIndirect { buffer, offset } | Ext::DrawIndexedIndirect { buffer, offset } => {
                s.u32(buffer);
                s.u32(offset);
            }
            Ext::IndirectCount {
                buffer,
                offset,
                index,
                work,
            } => {
                s.u32(buffer);
                s.u32(offset);
                s.u32(index);
                s.u32(work);
            }
            Ext::BufferVa { buffer, va, len } => {
                s.u32(buffer);
                s.u64(va);
                s.u64(len);
            }
            Ext::IndirectCall {
                args,
                first,
                stride,
                n,
                at,
                ops,
            } => {
                s.u32(args);
                s.u32(first);
                s.u32(stride);
                s.u32(n);
                s.u32(at);
                ops.encode(s);
            }
            Ext::IndirectCallEnd | Ext::ShaderReplay => {}
            Ext::ReadStreamOutputStatistics { offset } => s.u64(offset),
            Ext::SetStreamOutputTargets12 {
                buffers,
                offsets,
                sizes,
                filled,
                filled_offsets,
            } => {
                buffers.iter().for_each(|&v| s.u32(v));
                offsets.iter().for_each(|&v| s.u64(v));
                sizes.iter().for_each(|&v| s.u32(v));
                filled.iter().for_each(|&v| s.u32(v));
                filled_offsets.iter().for_each(|&v| s.u64(v));
            }
            Ext::StreamOutputQuery { buffer, offset } => {
                s.u32(buffer);
                s.u64(offset);
            }
            Ext::ResolveStreamOutputQueries {
                src,
                src_offset,
                count,
                dst,
                dst_offset,
                zero,
            } => {
                s.u32(src);
                s.u64(src_offset);
                s.u32(count);
                s.u32(dst);
                s.u64(dst_offset);
                s.bool(zero);
            }
            Ext::ImportSurface {
                luma,
                chroma,
                format,
                width,
                height,
                surface,
            } => [luma, chroma, format, width, height, surface]
                .iter()
                .for_each(|&v| s.u32(v)),
            Ext::PrewarmPipeline { state } => state.encode(s),
            Ext::PrewarmCompute { shader } => s.u32(shader),
            Ext::ViewSwizzle { view, swizzle } => {
                s.u32(view);
                swizzle.iter().for_each(|&c| s.u8(c));
            }
            Ext::CreateHeap { id, size, textures } => {
                s.u32(id);
                s.u64(size);
                s.u8(u8::from(textures));
            }
            Ext::Discard { id } => s.u32(id),
            Ext::UavCounter {
                view,
                buffer,
                offset,
            } => {
                s.u32(view);
                s.u32(buffer);
                s.u32(offset);
            }
            Ext::DescriptorHeap {
                id,
                count,
                samplers,
            } => {
                s.u32(id);
                s.u32(count);
                s.u8(u8::from(samplers));
            }
            Ext::HeapWrite {
                heap,
                first,
                entries,
            } => {
                s.u32(heap);
                s.u32(first);
                entries.encode(s);
            }
            Ext::HeapTables {
                stage,
                res,
                smp,
                bases,
            } => {
                s.u32(stage as u32);
                s.u32(res);
                s.u32(smp);
                bases.encode(s);
            }
            Ext::TilePool { id, size, heap } => {
                s.u32(id);
                s.u64(size);
                s.u32(heap);
            }
            Ext::ReserveTexture {
                resource,
                tile_w,
                tile_h,
                packed_mip,
            } => {
                s.u32(resource);
                s.u32(tile_w);
                s.u32(tile_h);
                s.u32(packed_mip);
            }
            Ext::TileMappings {
                resource,
                pool,
                runs,
            } => {
                s.u32(resource);
                s.u32(pool);
                runs.encode(s);
            }
            Ext::SetTessShaders { hs, ds } => {
                s.u32(hs);
                s.u32(ds);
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
            } => {
                for v in [context, color, depth, motion, exposure, reactive, output] {
                    s.u32(v);
                }
                params.encode(s);
            }
            Ext::Occlusion(o) => o.encode(s),
            Ext::ShareTexture { id, key } | Ext::OpenSharedTexture { id, key } => {
                s.u32(id);
                s.u64(key);
            }
            Ext::Timestamp {
                kind,
                target,
                offset,
            } => {
                s.u32(kind);
                s.u32(target);
                s.u64(offset);
            }
            Ext::GammaRamp { hwnd, ramp } => {
                s.u64(hwnd);
                ramp.encode(s);
            }
            Ext::HdrOutput { hwnd, space, meta } => {
                s.u64(hwnd);
                s.u32(space);
                meta.encode(s);
            }
            Ext::ResolveHint {
                src,
                dst,
                dst_subresource,
            } => {
                s.u32(src);
                s.u32(dst);
                s.u32(dst_subresource);
            }
            Ext::DepthBounds { min, max } => {
                s.f32(min);
                s.f32(max);
            }
            Ext::VertexBufferSizes { start_slot, sizes } => {
                s.u32(start_slot);
                sizes.encode(s);
            }
            Ext::QueueLane { lane } => s.u8(lane),
            Ext::LaneSignal { lane, point } => {
                s.u8(lane);
                s.u64(point);
            }
            Ext::ListClosed {
                list,
                generation,
                alloc,
                n_cmds,
                flags,
                word,
                device,
                ranges,
            } => {
                s.u32(list);
                s.u32(generation);
                s.u32(alloc);
                s.u32(n_cmds);
                s.u32(flags);
                s.u64(word);
                s.u64(device);
                ranges.encode(s);
            }
            Ext::Execute12 { queue, lists } => {
                s.u32(queue);
                lists.encode(s);
            }
            Ext::AllocReset { alloc, epoch, ack } => {
                s.u32(alloc);
                s.u64(epoch);
                s.u64(ack);
            }
            Ext::RootSig12 {
                id,
                flags,
                size,
                params,
                ranges,
                samplers,
            } => {
                s.u32(id);
                s.u32(flags);
                s.u32(size);
                params.encode(s);
                ranges.encode(s);
                samplers.encode(s);
            }
            Ext::Pso12 { id, word, desc } => {
                s.u32(id);
                s.u64(word);
                desc.encode(s);
            }
            Ext::Va12 {
                va,
                len,
                buffer,
                offset,
                flags,
            } => {
                s.u64(va);
                s.u64(len);
                s.u32(buffer);
                s.u64(offset);
                s.u32(flags);
            }
            Ext::PersistPass { persist } => s.bool(persist),
            Ext::CbSlab { buffer } => s.u32(buffer),
            Ext::LaneWait { lane, on, point } => {
                s.u8(lane);
                s.u8(on);
                s.u64(point);
            }
            Ext::CopyBufferToTexture {
                dst,
                dst_subresource,
                dst_box,
                src,
                offset,
                row_pitch,
                depth_pitch,
            } => {
                s.u32(dst);
                s.u32(dst_subresource);
                dst_box.encode(s);
                s.u32(src);
                s.u64(offset);
                s.u32(row_pitch);
                s.u32(depth_pitch);
            }
            Ext::Place {
                resource,
                heap,
                offset,
                size,
            } => {
                s.u32(resource);
                s.u32(heap);
                s.u64(offset);
                s.u64(size);
            }
            Ext::SetUnorderedAccessViews {
                stage,
                start_slot,
                views,
                counts,
            } => {
                s.u32(stage as u32);
                s.u32(start_slot);
                views.encode(s);
                counts.encode(s);
            }
            Ext::Dispatch { x, y, z } => {
                s.u32(x);
                s.u32(y);
                s.u32(z);
            }
            Ext::DispatchIndirect { buffer, offset } => {
                s.u32(buffer);
                s.u32(offset);
            }
            Ext::DispatchMesh {
                amplification,
                x,
                y,
                z,
                buffer,
                offset,
            } => {
                for v in [amplification, x, y, z, buffer, offset] {
                    s.u32(v);
                }
            }
            Ext::ClearUnorderedAccessView {
                view,
                float,
                values,
            } => {
                s.u32(view);
                s.bool(float);
                values.iter().for_each(|&v| s.u32(v));
            }
            Ext::CopyStructureCount { dst, offset, view } => {
                s.u32(dst);
                s.u32(offset);
                s.u32(view);
            }
            Ext::BufferMemory { buffer, addr, len } => {
                s.u32(buffer);
                s.u64(addr);
                s.u64(len);
            }
            Ext::ReadbackMemory {
                resource,
                subresource,
                src_box,
                addr,
                len,
                row_pitch,
                depth_pitch,
            } => {
                s.u32(resource);
                s.u32(subresource);
                encode_box(s, src_box);
                s.u64(addr);
                s.u64(len);
                s.u32(row_pitch);
                s.u32(depth_pitch);
            }
        }
    }

    /// Payload length in bytes.
    pub fn payload_len(&self) -> usize {
        let mut c = crate::wire::Counter(0);
        self.encode_payload(&mut c);
        c.0
    }

    /// Decodes and validates one 1.1 payload (`UnknownOpcode` for anything else). Never
    /// panics.
    pub fn decode(opcode: u16, flags: u16, payload: &'a [u8]) -> Result<Ext<'a>, DecodeError> {
        if flags != 0 {
            return Err(DecodeError::BadFlags { opcode, flags });
        }
        let r = &mut Reader::new(payload, opcode);
        let cmd = match opcode {
            op::CREATE_TEXTURE1D => Ext::CreateTexture1D {
                id: r.u32()?,
                desc: Item::decode(r)?,
                init: Data::decode(r)?,
            },
            op::CREATE_TEXTURE3D => Ext::CreateTexture3D {
                id: r.u32()?,
                desc: Item::decode(r)?,
                row_pitch: r.u32()?,
                depth_pitch: r.u32()?,
                init: Data::decode(r)?,
            },
            op::COPY_RESOURCE => Ext::CopyResource {
                dst: r.u32()?,
                src: r.u32()?,
            },
            op::COPY_SUBRESOURCE_REGION => Ext::CopySubresourceRegion {
                dst: r.u32()?,
                dst_subresource: r.u32()?,
                dst_x: r.u32()?,
                dst_y: r.u32()?,
                dst_z: r.u32()?,
                src: r.u32()?,
                src_subresource: r.u32()?,
                src_box: decode_box(r)?,
            },
            op::RESOLVE_SUBRESOURCE => Ext::ResolveSubresource {
                dst: r.u32()?,
                dst_subresource: r.u32()?,
                src: r.u32()?,
                src_subresource: r.u32()?,
                format: r.u32()?,
            },
            op::GENERATE_MIPS => Ext::GenerateMips { view: r.u32()? },
            op::READBACK => {
                let resource = r.u32()?;
                let subresource = r.u32()?;
                let src_box = decode_box(r)?;
                let offset = r.u64()?;
                let len = r.u64()?;
                if len == 0 || offset.checked_add(len).is_none() {
                    return Err(r.bad("readback range"));
                }
                Ext::Readback {
                    resource,
                    subresource,
                    src_box,
                    offset,
                    len,
                    row_pitch: r.u32()?,
                    depth_pitch: r.u32()?,
                }
            }
            op::PRESENT_REGION => {
                let (left, top, right, bottom) = (r.u32()?, r.u32()?, r.u32()?, r.u32()?);
                if left >= right || top >= bottom {
                    return Err(r.bad("present region"));
                }
                Ext::PresentRegion {
                    left,
                    top,
                    right,
                    bottom,
                }
            }
            op::CREATE_UAV => Ext::CreateUnorderedAccessView {
                id: r.u32()?,
                desc: Item::decode(r)?,
            },
            op::SET_COMPUTE_SHADER => Ext::SetComputeShader { shader: r.u32()? },
            op::SET_GEOMETRY_SHADER => Ext::SetGeometryShader { shader: r.u32()? },
            op::CREATE_STREAM_OUTPUT => {
                let id = r.u32()?;
                let shader = r.u32()?;
                let rasterize = r.bool("rasterize")?;
                let mut strides = [0u32; 4];
                for v in &mut strides {
                    *v = r.u32()?;
                }
                let entries: List<'_, SoDecl> =
                    List::decode(r, limits::SO_ENTRIES, "stream output entries")?;
                for e in entries.iter() {
                    let gap = e.register == 0xff;
                    if e.slot >= 4
                        || e.count == 0
                        || (!gap && u32::from(e.lane) + u32::from(e.count) > 4)
                    {
                        return Err(r.bad("stream output entry"));
                    }
                }
                if strides.iter().any(|&s| s % 4 != 0 || s > limits::SO_STRIDE) {
                    return Err(r.bad("stream output stride"));
                }
                Ext::CreateStreamOutput {
                    id,
                    shader,
                    rasterize,
                    strides,
                    entries,
                }
            }
            op::SET_SO_TARGETS => {
                let mut buffers = [0u32; 4];
                for v in &mut buffers {
                    *v = r.u32()?;
                }
                let mut offsets = [0u32; 4];
                for v in &mut offsets {
                    *v = r.u32()?;
                }
                Ext::SetStreamOutputTargets { buffers, offsets }
            }
            op::DRAW_AUTO => Ext::DrawAuto,
            op::DRAW_INDIRECT | op::DRAW_INDEXED_INDIRECT => {
                let (buffer, offset) = (r.u32()?, r.u32()?);
                if !offset.is_multiple_of(4) {
                    return Err(r.bad("indirect arguments offset"));
                }
                if opcode == op::DRAW_INDIRECT {
                    Ext::DrawIndirect { buffer, offset }
                } else {
                    Ext::DrawIndexedIndirect { buffer, offset }
                }
            }
            op::INDIRECT_COUNT => {
                let (buffer, offset, index, work) = (r.u32()?, r.u32()?, r.u32()?, r.u32()?);
                if !offset.is_multiple_of(4) {
                    return Err(r.bad("indirect count offset"));
                }
                Ext::IndirectCount {
                    buffer,
                    offset,
                    index,
                    work,
                }
            }
            op::BUFFER_VA => Ext::BufferVa {
                buffer: r.u32()?,
                va: r.u64()?,
                len: r.u64()?,
            },
            op::INDIRECT_CALL => {
                let (args, first, stride, n, at) =
                    (r.u32()?, r.u32()?, r.u32()?, r.u32()?, r.u32()?);
                let ops: List<'_, u32> =
                    List::decode(r, crate::roots::MAX_OP_WORDS, "indirect root ops")?;
                let words: alloc::vec::Vec<u32> = ops.iter().collect();
                let parsed = crate::roots::decode(&words).map_err(|w| r.bad(w))?;
                if !first.is_multiple_of(4)
                    || !stride.is_multiple_of(4)
                    || !at.is_multiple_of(4)
                    || at >= stride
                    || n > crate::roots::MAX_RECORDS
                    || parsed
                        .iter()
                        .any(|o| o.at.checked_add(o.bytes()).is_none_or(|e| e > stride))
                {
                    return Err(r.bad("indirect call records"));
                }
                Ext::IndirectCall {
                    args,
                    first,
                    stride,
                    n,
                    at,
                    ops,
                }
            }
            op::INDIRECT_CALL_END => Ext::IndirectCallEnd,
            op::SHADER_REPLAY => Ext::ShaderReplay,
            op::PREWARM_PIPELINE => Ext::PrewarmPipeline {
                state: Item::decode(r)?,
            },
            op::PREWARM_COMPUTE => Ext::PrewarmCompute { shader: r.u32()? },
            op::DISCARD => Ext::Discard { id: r.u32()? },
            op::RESOLVE_HINT => Ext::ResolveHint {
                src: r.u32()?,
                dst: r.u32()?,
                dst_subresource: r.u32()?,
            },
            op::DEPTH_BOUNDS => {
                let (min, max) = (r.f32()?, r.f32()?);
                // NaN fails both comparisons, so it is refused too
                if !((0.0..=1.0).contains(&min) && (0.0..=1.0).contains(&max) && min <= max) {
                    return Err(r.bad("depth bounds"));
                }
                Ext::DepthBounds { min, max }
            }
            op::VERTEX_BUFFER_SIZES => {
                let start_slot = r.u32()?;
                let sizes: List<'_, u32> =
                    List::decode(r, limits::VERTEX_BUFFERS, "vertex buffer sizes")?;
                slots_fit(r, start_slot, sizes.len(), limits::VERTEX_BUFFERS)?;
                Ext::VertexBufferSizes { start_slot, sizes }
            }
            op::QUEUE_LANE => {
                let lane = r.u8()?;
                if crate::asyncq::split_lane_byte(lane).is_none() {
                    return Err(r.bad("queue lane"));
                }
                Ext::QueueLane { lane }
            }
            op::LANE_SIGNAL => {
                let (lane, point) = (r.u8()?, r.u64()?);
                if usize::from(lane) >= crate::asyncq::LANES || point == 0 {
                    return Err(r.bad("lane signal"));
                }
                Ext::LaneSignal { lane, point }
            }
            op::LIST_CLOSED => {
                let (list, generation, alloc, n_cmds) = (r.u32()?, r.u32()?, r.u32()?, r.u32()?);
                let (flags, word, device) = (r.u32()?, r.u64()?, r.u64()?);
                if flags & !list_flags::ALL != 0
                    || !word.is_multiple_of(8)
                    || !device.is_multiple_of(8)
                {
                    return Err(r.bad("list closed"));
                }
                let ranges: List<'_, ArenaRange> =
                    List::decode(r, limits::ARENA_RANGES, "arena ranges")?;
                if ranges.is_empty() || !ranges.iter().all(|g| arena_range_ok(&g)) {
                    return Err(r.bad("arena ranges"));
                }
                Ext::ListClosed {
                    list,
                    generation,
                    alloc,
                    n_cmds,
                    flags,
                    word,
                    device,
                    ranges,
                }
            }
            op::EXECUTE12 => {
                let queue = r.u32()?;
                let lists: List<'_, ListRef> = List::decode(r, limits::EXECUTE_LISTS, "lists")?;
                if !matches!(queue, 0 | 2 | 3) || lists.is_empty() {
                    return Err(r.bad("execute lists"));
                }
                Ext::Execute12 { queue, lists }
            }
            op::ALLOC_RESET => {
                let (alloc, epoch, ack) = (r.u32()?, r.u64()?, r.u64()?);
                if epoch == 0 || !ack.is_multiple_of(8) {
                    return Err(r.bad("allocator reset"));
                }
                Ext::AllocReset { alloc, epoch, ack }
            }
            op::ROOT_SIG12 => {
                let (id, flags, size) = (r.u32()?, r.u32()?, r.u32()?);
                let params: List<'_, RootParam12> =
                    List::decode(r, limits::ROOT_PARAMS, "root parameters")?;
                let ranges: List<'_, RootRange12> =
                    List::decode(r, limits::ROOT_RANGES, "descriptor ranges")?;
                let samplers: List<'_, StaticSampler12> =
                    List::decode(r, limits::STATIC_SAMPLERS, "static samplers")?;
                if !root_sig12_ok(
                    size,
                    ranges.len() as u32,
                    params.iter(),
                    ranges.iter(),
                    samplers.iter(),
                ) {
                    return Err(r.bad("root signature"));
                }
                Ext::RootSig12 {
                    id,
                    flags,
                    size,
                    params,
                    ranges,
                    samplers,
                }
            }
            op::PSO12 => {
                let (id, word) = (r.u32()?, r.u64()?);
                let desc = Pso12Desc::decode(r)?;
                if desc.kind > 2
                    || desc.rtv_count > limits::RENDER_TARGETS
                    || !word.is_multiple_of(8)
                {
                    return Err(r.bad("pipeline state"));
                }
                Ext::Pso12 { id, word, desc }
            }
            op::VA12 => {
                let (va, len, buffer, offset) = (r.u64()?, r.u64()?, r.u32()?, r.u64()?);
                let flags = r.u32()?;
                if buffer == 0 || va.checked_add(len).is_none() || offset.checked_add(len).is_none()
                {
                    return Err(r.bad("virtual address range"));
                }
                if flags & !va12_flags::ALL != 0 {
                    return Err(r.bad("Va12 flags"));
                }
                Ext::Va12 {
                    va,
                    len,
                    buffer,
                    offset,
                    flags,
                }
            }
            op::PERSIST_PASS => Ext::PersistPass {
                persist: r.bool("persist")?,
            },
            op::CB_SLAB => Ext::CbSlab { buffer: r.u32()? },
            op::LANE_WAIT => {
                let (lane, on, point) = (r.u8()?, r.u8()?, r.u64()?);
                let lanes = crate::asyncq::LANES;
                if usize::from(lane) >= lanes
                    || usize::from(on) >= lanes
                    || on == lane
                    || point == 0
                {
                    return Err(r.bad("lane wait"));
                }
                Ext::LaneWait { lane, on, point }
            }
            op::UAV_COUNTER => Ext::UavCounter {
                view: r.u32()?,
                buffer: r.u32()?,
                offset: r.u32()?,
            },
            op::DESCRIPTOR_HEAP => {
                let id = r.u32()?;
                let count = r.u32()?;
                let samplers = match r.u8()? {
                    0 => false,
                    1 => true,
                    _ => return Err(r.bad("descriptor heap kind")),
                };
                let max = if samplers {
                    limits::SAMPLER_HEAP_DESCRIPTORS
                } else {
                    limits::HEAP_DESCRIPTORS
                };
                if count > max {
                    return Err(r.bad("descriptor heap size"));
                }
                Ext::DescriptorHeap {
                    id,
                    count,
                    samplers,
                }
            }
            op::HEAP_WRITE => {
                let heap = r.u32()?;
                let first = r.u32()?;
                let entries: List<'_, u32> = List::decode(
                    r,
                    limits::HEAP_WRITE_RECORDS * heap_record::WORDS as u32,
                    "heap records",
                )?;
                let n = entries.len() / heap_record::WORDS;
                if !entries.len().is_multiple_of(heap_record::WORDS)
                    || n == 0
                    || first
                        .checked_add(n as u32)
                        .is_none_or(|e| e > limits::HEAP_DESCRIPTORS)
                {
                    return Err(r.bad("heap records"));
                }
                Ext::HeapWrite {
                    heap,
                    first,
                    entries,
                }
            }
            op::SET_TESS_SHADERS => Ext::SetTessShaders {
                hs: r.u32()?,
                ds: r.u32()?,
            },
            op::UPSCALE => Ext::Upscale {
                context: r.u32()?,
                color: r.u32()?,
                depth: r.u32()?,
                motion: r.u32()?,
                exposure: r.u32()?,
                reactive: r.u32()?,
                output: r.u32()?,
                params: UpscaleParams::decode(r)?,
            },
            op::SHARE_TEXTURE => Ext::ShareTexture {
                id: r.u32()?,
                key: r.u64()?,
            },
            op::OCCLUSION => Ext::Occlusion(crate::occlusion::Occlusion::decode(r)?),
            op::OPEN_SHARED_TEXTURE => Ext::OpenSharedTexture {
                id: r.u32()?,
                key: r.u64()?,
            },
            op::TIMESTAMP => {
                let (kind, target, offset) = (r.u32()?, r.u32()?, r.u64()?);
                if !matches!(
                    kind,
                    timestamp::GPU | timestamp::CLOCK | timestamp::GPU_REPEAT
                ) {
                    return Err(r.bad("timestamp kind"));
                }
                if !offset.is_multiple_of(8) || target == 0 {
                    return Err(r.bad("timestamp target"));
                }
                Ext::Timestamp {
                    kind,
                    target,
                    offset,
                }
            }
            op::GAMMA_RAMP => {
                let hwnd = r.u64()?;
                let ramp = List::decode(r, gamma::WORDS, "gamma ramp")?;
                if !ramp.is_empty() && ramp.len() != gamma::WORDS as usize {
                    return Err(r.bad("gamma ramp size"));
                }
                Ext::GammaRamp { hwnd, ramp }
            }
            op::HDR_OUTPUT => {
                let hwnd = r.u64()?;
                let space = r.u32()?;
                if crate::hdr::Space::from_wire(space).is_none() {
                    return Err(r.bad("hdr colour space"));
                }
                let meta = List::decode(r, crate::hdr::META_WORDS, "hdr metadata")?;
                if !meta.is_empty() && meta.len() != crate::hdr::META_WORDS as usize {
                    return Err(r.bad("hdr metadata size"));
                }
                Ext::HdrOutput { hwnd, space, meta }
            }
            op::HEAP_TABLES => {
                // (hull / domain stages: 1.20, read by tessellated draws)
                let stage = ShaderStage::decode_bound(r)?;
                Ext::HeapTables {
                    stage,
                    res: r.u32()?,
                    smp: r.u32()?,
                    bases: List::decode(r, limits::HEAP_TABLES, "heap tables")?,
                }
            }
            op::TILE_POOL => {
                let (id, size, heap) = (r.u32()?, r.u64()?, r.u32()?);
                if size < TileRun::TILE_BYTES {
                    return Err(r.bad("tile pool size"));
                }
                Ext::TilePool { id, size, heap }
            }
            op::RESERVE_TEXTURE => {
                let (resource, tile_w, tile_h, packed_mip) =
                    (r.u32()?, r.u32()?, r.u32()?, r.u32()?);
                let edge = |e: u32| e.is_power_of_two() && e <= limits::TILE_EDGE;
                if !edge(tile_w) || !edge(tile_h) || packed_mip > 15 {
                    return Err(r.bad("reserved texture tile shape"));
                }
                Ext::ReserveTexture {
                    resource,
                    tile_w,
                    tile_h,
                    packed_mip,
                }
            }
            op::TILE_MAPPINGS => {
                let (resource, pool) = (r.u32()?, r.u32()?);
                let runs: List<'a, TileRun> = List::decode(r, limits::TILE_RUNS, "tile runs")?;
                let fits = |t: TileRun| {
                    t.w != 0
                        && t.x.checked_add(t.w).is_some()
                        && if pool == 0 {
                            t.heap_tile == TileRun::UNMAPPED
                        } else {
                            t.heap_tile.checked_add(t.w).is_some()
                        }
                };
                if runs.is_empty() || !runs.iter().all(fits) {
                    return Err(r.bad("tile runs"));
                }
                Ext::TileMappings {
                    resource,
                    pool,
                    runs,
                }
            }
            op::COPY_BUFFER_TO_TEXTURE => {
                let dst = r.u32()?;
                let dst_subresource = r.u32()?;
                let dst_box: Box3 = Item::decode(r)?;
                if dst_box.right <= dst_box.left
                    || dst_box.bottom <= dst_box.top
                    || dst_box.back <= dst_box.front
                {
                    return Err(r.bad("buffer to texture box"));
                }
                Ext::CopyBufferToTexture {
                    dst,
                    dst_subresource,
                    dst_box,
                    src: r.u32()?,
                    offset: r.u64()?,
                    row_pitch: r.u32()?,
                    depth_pitch: r.u32()?,
                }
            }
            op::VIEW_SWIZZLE => {
                let view = r.u32()?;
                let swizzle = [r.u8()?, r.u8()?, r.u8()?, r.u8()?];
                if swizzle.iter().any(|&c| c > swizzle::ONE) {
                    return Err(r.bad("view swizzle"));
                }
                Ext::ViewSwizzle { view, swizzle }
            }
            op::CREATE_HEAP => {
                let (id, size) = (r.u32()?, r.u64()?);
                let textures = match r.u8()? {
                    0 => false,
                    1 => true,
                    _ => return Err(r.bad("heap kind")),
                };
                if size == 0 {
                    return Err(r.bad("heap size"));
                }
                Ext::CreateHeap { id, size, textures }
            }
            op::PLACE => {
                let (resource, heap, offset, size) = (r.u32()?, r.u32()?, r.u64()?, r.u64()?);
                if size == 0 || offset.checked_add(size).is_none() {
                    return Err(r.bad("placement"));
                }
                Ext::Place {
                    resource,
                    heap,
                    offset,
                    size,
                }
            }
            op::READ_SO_STATISTICS => Ext::ReadStreamOutputStatistics { offset: r.u64()? },
            op::SET_SO_TARGETS12 => {
                let mut buffers = [0u32; 4];
                for v in &mut buffers {
                    *v = r.u32()?;
                }
                let mut offsets = [0u64; 4];
                for v in &mut offsets {
                    *v = r.u64()?;
                }
                let mut sizes = [0u32; 4];
                for v in &mut sizes {
                    *v = r.u32()?;
                }
                let mut filled = [0u32; 4];
                for v in &mut filled {
                    *v = r.u32()?;
                }
                let mut filled_offsets = [0u64; 4];
                for v in &mut filled_offsets {
                    *v = r.u64()?;
                }
                let aligned = |v: u64| v.is_multiple_of(4);
                if !offsets.iter().chain(&filled_offsets).all(|&v| aligned(v))
                    || !sizes.iter().all(|&v| aligned(u64::from(v)))
                {
                    return Err(r.bad("stream output target alignment"));
                }
                Ext::SetStreamOutputTargets12 {
                    buffers,
                    offsets,
                    sizes,
                    filled,
                    filled_offsets,
                }
            }
            op::SO_QUERY => {
                let (buffer, offset) = (r.u32()?, r.u64()?);
                if !offset.is_multiple_of(4) {
                    return Err(r.bad("stream output query offset"));
                }
                Ext::StreamOutputQuery { buffer, offset }
            }
            op::RESOLVE_SO_QUERIES => {
                let (src, src_offset, count) = (r.u32()?, r.u64()?, r.u32()?);
                let (dst, dst_offset, zero) = (r.u32()?, r.u64()?, r.bool("zero")?);
                if !src_offset.is_multiple_of(8)
                    || !dst_offset.is_multiple_of(8)
                    || count == 0
                    || count > limits::SO_QUERIES
                {
                    return Err(r.bad("stream output query resolve"));
                }
                Ext::ResolveStreamOutputQueries {
                    src,
                    src_offset,
                    count,
                    dst,
                    dst_offset,
                    zero,
                }
            }
            op::IMPORT_SURFACE => {
                let (luma, chroma, format) = (r.u32()?, r.u32()?, r.u32()?);
                let (width, height, surface) = (r.u32()?, r.u32()?, r.u32()?);
                if !matches!(format, 103 | 104) {
                    return Err(r.bad("import format (NV12 or P010)"));
                }
                if luma == chroma
                    || width == 0
                    || height == 0
                    || !width.is_multiple_of(2)
                    || !height.is_multiple_of(2)
                {
                    return Err(r.bad("import surface"));
                }
                Ext::ImportSurface {
                    luma,
                    chroma,
                    format,
                    width,
                    height,
                    surface,
                }
            }
            op::SET_UAVS => {
                let stage = ShaderStage::decode(r)?;
                if !matches!(stage, ShaderStage::Pixel | ShaderStage::Compute) {
                    return Err(r.bad("UAV stage"));
                }
                let start_slot = r.u32()?;
                let views: List<'_, u32> = List::decode(r, limits::UAVS, "UAVs")?;
                slots_fit(r, start_slot, views.len(), limits::UAVS)?;
                let counts: List<'_, u32> = List::decode(r, limits::UAVS, "UAV counts")?;
                if !counts.is_empty() && counts.len() != views.len() {
                    return Err(r.bad("UAV counts"));
                }
                Ext::SetUnorderedAccessViews {
                    stage,
                    start_slot,
                    views,
                    counts,
                }
            }
            op::DISPATCH => {
                let (x, y, z) = (r.u32()?, r.u32()?, r.u32()?);
                if [x, y, z].iter().any(|&n| n > limits::DISPATCH_GROUPS) {
                    return Err(r.bad("dispatch group count"));
                }
                Ext::Dispatch { x, y, z }
            }
            op::DISPATCH_INDIRECT => {
                let (buffer, offset) = (r.u32()?, r.u32()?);
                if !offset.is_multiple_of(4) {
                    return Err(r.bad("indirect arguments offset"));
                }
                Ext::DispatchIndirect { buffer, offset }
            }
            op::DISPATCH_MESH => {
                let amplification = r.u32()?;
                let (x, y, z) = (r.u32()?, r.u32()?, r.u32()?);
                let (buffer, offset) = (r.u32()?, r.u32()?);
                if buffer == 0 {
                    // (each dimension checked first: three of them fit a u64)
                    if [x, y, z].iter().any(|&n| n > limits::MESH_GROUPS)
                        || u64::from(x) * u64::from(y) * u64::from(z) > limits::MESH_GRID
                        || offset != 0
                    {
                        return Err(r.bad("mesh grid"));
                    }
                } else if x | y | z != 0 || !offset.is_multiple_of(4) {
                    return Err(r.bad("indirect mesh arguments"));
                }
                Ext::DispatchMesh {
                    amplification,
                    x,
                    y,
                    z,
                    buffer,
                    offset,
                }
            }
            op::CLEAR_UAV => Ext::ClearUnorderedAccessView {
                view: r.u32()?,
                float: r.bool("float")?,
                values: Scalar::get(r, "values")?,
            },
            op::COPY_STRUCTURE_COUNT => {
                let (dst, offset, view) = (r.u32()?, r.u32()?, r.u32()?);
                if !offset.is_multiple_of(4) {
                    return Err(r.bad("structure count offset"));
                }
                Ext::CopyStructureCount { dst, offset, view }
            }
            op::BUFFER_MEMORY => {
                let (buffer, addr, len) = (r.u32()?, r.u64()?, r.u64()?);
                if addr == 0
                    || len == 0
                    || !addr.is_multiple_of(BUFFER_MEMORY_ALIGN)
                    || !len.is_multiple_of(BUFFER_MEMORY_ALIGN)
                    || addr.checked_add(len).is_none()
                {
                    return Err(r.bad("buffer memory region"));
                }
                Ext::BufferMemory { buffer, addr, len }
            }
            op::READBACK_MEMORY => {
                let resource = r.u32()?;
                let subresource = r.u32()?;
                let src_box = decode_box(r)?;
                let (addr, len) = (r.u64()?, r.u64()?);
                if addr == 0
                    || len == 0
                    || !addr.is_multiple_of(BUFFER_MEMORY_ALIGN)
                    || !len.is_multiple_of(BUFFER_MEMORY_ALIGN)
                    || addr.checked_add(len).is_none()
                {
                    return Err(r.bad("readback memory region"));
                }
                Ext::ReadbackMemory {
                    resource,
                    subresource,
                    src_box,
                    addr,
                    len,
                    row_pitch: r.u32()?,
                    depth_pitch: r.u32()?,
                }
            }
            _ => return Err(DecodeError::UnknownOpcode(opcode)),
        };
        r.clone().finish()?;
        Ok(cmd)
    }
}

/// A command of any protocol version (what a 1.1 consumer decodes).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Any<'a> {
    Core(Cmd<'a>),
    Ext(Ext<'a>),
}

/// Out-of-line Ext decoder for [`Any::decode`]. Intentionally not `#[cold]` so D3D12 Ext-heavy
/// streams keep normal branch layout while keeping `Any::decode`'s Core frame compact in L1I.
#[inline(never)]
fn decode_ext_for_any<'a>(opcode: u16, payload: &'a [u8]) -> Result<Any<'a>, DecodeError> {
    Ext::decode(opcode, 0, payload).map(Any::Ext)
}

impl<'a> Any<'a> {
    /// Decodes and validates one payload of any known opcode. Never panics.
    pub fn decode(opcode: u16, flags: u16, payload: &'a [u8]) -> Result<Any<'a>, DecodeError> {
        if flags != 0 {
            return Err(DecodeError::BadFlags { opcode, flags });
        }
        decode_core(opcode, payload, Any::Core, decode_ext_for_any)
    }
}

impl<'a> From<Cmd<'a>> for Any<'a> {
    fn from(c: Cmd<'a>) -> Self {
        Any::Core(c)
    }
}

impl<'a> From<Ext<'a>> for Any<'a> {
    fn from(c: Ext<'a>) -> Self {
        Any::Ext(c)
    }
}

/// Something the producer can push: an opcode and a payload encoding.
pub trait Command {
    fn opcode(&self) -> u16;
    fn encode_payload<S: Sink>(&self, s: &mut S);
    fn payload_len(&self) -> usize {
        let mut c = crate::wire::Counter(0);
        self.encode_payload(&mut c);
        c.0
    }
}

impl Command for Cmd<'_> {
    fn opcode(&self) -> u16 {
        Cmd::opcode(self)
    }
    fn encode_payload<S: Sink>(&self, s: &mut S) {
        Cmd::encode_payload(self, s)
    }
}

impl Command for Ext<'_> {
    fn opcode(&self) -> u16 {
        Ext::opcode(self)
    }
    fn encode_payload<S: Sink>(&self, s: &mut S) {
        Ext::encode_payload(self, s)
    }
}

impl Command for Any<'_> {
    fn opcode(&self) -> u16 {
        match self {
            Any::Core(c) => c.opcode(),
            Any::Ext(c) => c.opcode(),
        }
    }
    fn encode_payload<S: Sink>(&self, s: &mut S) {
        match self {
            Any::Core(c) => c.encode_payload(s),
            Any::Ext(c) => c.encode_payload(s),
        }
    }
}

// ---------------------------------------------------------------- records

/// Encodes one full record (header + payload, unpadded) into a `Vec` (tests, tooling).
pub fn encode_record<C: Command + ?Sized>(cmd: &C) -> alloc::vec::Vec<u8> {
    let len = RECORD_HEADER + cmd.payload_len();
    let mut v = alloc::vec::Vec::with_capacity(len);
    v.put(&(len as u32).to_le_bytes());
    v.put(&cmd.opcode().to_le_bytes());
    v.put(&0u16.to_le_bytes());
    cmd.encode_payload(&mut v);
    v
}

/// Splits a full record into (opcode, flags, payload); its length must match exactly.
fn split_record(rec: &[u8]) -> Result<(u16, u16, &[u8]), DecodeError> {
    let Some((hdr, payload)) = rec.split_first_chunk::<RECORD_HEADER>() else {
        return Err(DecodeError::Truncated { opcode: 0 });
    };
    let len = u32::from_le_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as usize;
    let opcode = u16::from_le_bytes([hdr[4], hdr[5]]);
    let flags = u16::from_le_bytes([hdr[6], hdr[7]]);
    if len != rec.len() {
        return Err(DecodeError::Truncated { opcode });
    }
    Ok((opcode, flags, payload))
}

/// Decodes one full 1.0 record as produced by [`encode_record`] (length must match exactly).
pub fn decode_record(rec: &[u8]) -> Result<Cmd<'_>, DecodeError> {
    let (opcode, flags, payload) = split_record(rec)?;
    Cmd::decode(opcode, flags, payload)
}

/// Decodes one full record of any protocol version.
pub fn decode_any_record(rec: &[u8]) -> Result<Any<'_>, DecodeError> {
    let (opcode, flags, payload) = split_record(rec)?;
    Any::decode(opcode, flags, payload)
}

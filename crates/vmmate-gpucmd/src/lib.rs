//! vmmate-gpucmd: the GPU command transport between VMMate's Windows-side Direct3D 11
//! (vmmate-d3d, the producer) and its Unix-side Metal backend (vmmate-metal, the
//! consumer) — the M2 step 6 data path.
//!
//! - [`ring`]: the SPSC shared-memory ring (header, cursors, wraparound, batching).
//! - [`cmd`]: the versioned, compact command encoding (D3D11 subset, pass/state model;
//!   1.0 = `Cmd`, 1.1 adds `Ext`: 1D/3D textures, copies, resolve, mips, readback;
//!   1.2 adds the `PresentRegion` hint, 1.3 compute and unordered access views).
//! - [`wire`]: little-endian encoding primitives and the bounds-checked reader.
//! - [`manifest`]: pipeline manifests (which pipelines an app built: identifiers only),
//!   recorded by the executor and merged by the controller.
//! - [`diag`]: always-on diagnostic lines to stderr that never panic, block or split
//!   (the native side, vmmate-display and vmmate-gpu, and the PE side, vmmate-d3d).
//! - [`dxbcnext`]: the `VMMATE_DXBC_NEXT` route line's counts and format (the executor prints it).
//! - [`tbdrspec`]: the speculative tile-store and memoryless policy (block TB2).
//! - [`passgraph`]: the pass reorder-and-merge planner (block PG1, the `tbdr reorder` line).
//! - [`coldcompile`]: the `cold-compile:` line's counters and format (PLA3, the executor prints it).
//! - [`dispstats`]: present feedback, what the display did with each presented image (S1).
//!
//! `no_std` + `alloc`: builds for x86_64-pc-windows-gnu (producer) and the host (consumer).
//! The consumer treats every byte it reads from the producer as untrusted input.

#![no_std]

extern crate alloc;
#[cfg(test)]
extern crate std;

pub mod asyncq;
pub mod clearelide;
pub mod cmd;
pub mod cmd12;
pub mod coldcompile;
pub mod copyq;
pub mod diag;
pub mod dispstats;
pub mod dsblind;
pub mod dxbcnext;
pub mod hazard;
pub mod hdr;
pub mod indirect;
/// LQ1 frame latency: the executor's queue depth policy (docs/designs/frame-latency.md).
pub mod latency;
pub mod lazydepth;
pub mod libbatch;
pub mod lookahead;
pub mod manifest;
pub mod occlusion;
pub mod passgraph;
pub mod pipesplit;
pub mod presentwait;
pub mod resume;
pub mod ring;
pub mod roots;
pub mod shaderpack;
pub mod slotmap;
pub mod startpipe;
pub mod statline;
pub mod tbdrspec;
pub mod upload;
pub mod vsync;
pub mod waitword;
pub mod wire;

#[cfg(test)]
mod flip_tests;

pub use cmd::{Any, Cmd, Command, Data, Ext, decode_any_record, decode_record, encode_record};
pub use ring::{
    Consumer, Error, FenceCell, GpuHello, OwnedRing, Producer, ProgressCell, PushError, RingError,
    SpaceCell, WaitWords, hello_flags,
};
pub use wire::{DecodeError, List};

/// The first minor version whose consumer runs D3D12 mesh pipelines: `cmd::ShaderStage::Mesh`
/// and `Amplification` in `CreateShader`, `Ext::DispatchMesh`.
pub const MINOR_MESH: u16 = 25;
/// Reserved textures, consumer side (Metal page fit, mapping regions; minor [`tiles::MINOR`]).
pub mod tiles;
/// The first minor version whose consumer counts occlusion queries: `Ext::Occlusion`
/// (docs/designs/gpu-occlusion.md).
pub const MINOR_OCCLUSION: u16 = 29;

/// Protocol version: major changes break the wire format; minor adds opcodes (1.1: `Ext`,
/// 1.2: `Ext::PresentRegion`, 1.3: compute shaders, dispatches and UAVs, 1.4:
/// `Ext::BufferMemory` and the consumer's version in the ring header, 1.5:
/// `Ext::ReadbackMemory`, 1.6: `Ext::SetGeometryShader`, 1.7: stream output, 1.8:
/// `Ext::ReadStreamOutputStatistics`, 1.9: `Ext::ImportSurface`, 1.10: `Ext::PrewarmPipeline` and
/// `Ext::PrewarmCompute`, 1.11: `Ext::ViewSwizzle`, 1.12: `Ext::CreateHeap` and `Ext::Place`, 1.13: 16 UAV slots, `limits::REGISTER_UAVS`, 1.14: typed UAV slots 16-31, `limits::UAVS`, 1.15: `Ext::Discard`, 1.16: `Ext::CopyBufferToTexture`, 1.17: `Ext::ResolveHint`, 1.18: `Ext::UavCounter`, 1.19: `Ext::DescriptorHeap`, `Ext::HeapWrite` and `Ext::HeapTables`, 1.20: `Ext::SetTessShaders`, 1.21: DXBC hull / domain shaders in CreateShader, 1.22: `Ext::Upscale`, the consumer's GPU hello in the ring header, `ring::GpuHello`, `Ext::ShareTexture` and `Ext::OpenSharedTexture`, 1.23: `cmd::blend_ext` in `RtBlend`, A8-as-R8 render targets, 1.24: `Ext::DrawIndirect` and `Ext::DrawIndexedIndirect`, validated on the GPU: `indirect`, 1.25: D3D12 mesh pipelines (`cmd::ShaderStage::Mesh` and `Amplification`, `Ext::DispatchMesh`), 1.26: `Ext::Timestamp`, 1.27: D3D12 stream output (`Ext::SetStreamOutputTargets12`, `Ext::StreamOutputQuery`, `Ext::ResolveStreamOutputQueries`), 1.28: `Ext::GammaRamp`, 1.29: `Ext::Occlusion`, 1.30: the ring header's vblank cell `ring::OFF_VBLANK`, 1.31: reserved textures (`Ext::TilePool`, `Ext::ReserveTexture`, `Ext::TileMappings`) and `Ext::DepthBounds`, each also gated on its hello flag, 1.32: async compute lanes, `Ext::QueueLane`, `Ext::LaneSignal` and `Ext::LaneWait`, `asyncq::MINOR`, gated on `hello_flags::ASYNC_COMPUTE`, 1.33: `Ext::IndirectCount`, 1.34: `Ext::BufferVa`, `Ext::IndirectCall` and `Ext::IndirectCallEnd`: `roots`, 1.35: `Ext::HdrOutput` (PLACEHOLDER), 1.36: `Ext::ShaderReplay` (`shaderpack`), 1.37: the packed 16-bit texture formats B5G6R5_UNORM, B5G5R5A1_UNORM and B4G4R4A4_UNORM, sampled in D3D's channel order (PLACEHOLDER), 1.38: `Ext::VertexBufferSizes` (PLACEHOLDER), 1.39: D3D12 command lists on Metal 4,
/// `Ext::ListClosed`, `Ext::Execute12`, `Ext::AllocReset`, `Ext::RootSig12`, `Ext::Pso12` and
/// `Ext::Va12` with their `cmd12` streams, gated on `hello_flags::D3D12_MTL4`: [`MINOR_D3D12_MTL4`],
/// 1.40: persistent pass bindings (`Ext::PersistPass`, [`MINOR_PERSIST_PASS`]): graphics bindings
/// survive `BeginPass` and unbound `ClearRenderTargetView` / `ClearDepthStencilView` /
/// `Ext::Discard` may appear inside an open pass without ending it,
/// 1.41: dynamic constant-buffer slabs (`Ext::CbSlab`, [`MINOR_CB_RANGE_SIZE`]): marks a
/// buffer as a sub-allocated CB slab so the consumer honours non-zero `size` on
/// `Cmd::SetConstantBuffer` as the slice's readable upper bound (reads past `offset + size`
/// return zero; non-slab buffers stay on the pre-1.41 path).
pub const VERSION_MAJOR: u16 = 1;
pub const VERSION_MINOR: u16 = 41;
/// The first minor version whose consumer honours `cmd::blend_ext`.
pub const MINOR_BLEND_EXT: u16 = 23;
/// The first minor version whose consumer takes `Ext::Timestamp`.
pub const MINOR_TIMESTAMPS: u16 = 26;
/// The first minor version whose consumer runs `Ext::DrawIndirect` and
/// `Ext::DrawIndexedIndirect`.
pub const MINOR_DRAW_INDIRECT: u16 = 24;
/// The first minor version whose consumer runs `Ext::IndirectCount` before an indirect draw
/// or dispatch (D3D12 ExecuteIndirect count buffers on the GPU).
pub const MINOR_INDIRECT_COUNT: u16 = 33;
/// The first minor version whose consumer runs D3D12 ExecuteIndirect root arguments on the GPU:
/// `Ext::BufferVa`, `Ext::IndirectCall` and `Ext::IndirectCallEnd` (lane
/// d3d12-indirect-rootargs, `roots`).
pub const MINOR_INDIRECT_CALL: u16 = 34;
/// The first minor version whose consumer creates textures of the packed 16-bit DXGI formats
/// (B5G6R5_UNORM, B5G5R5A1_UNORM, B4G4R4A4_UNORM; Direct3D 9's R5G6B5, A1R5G5B5 and A4R4G4B4
/// upload as they are; PLACEHOLDER: the train numbers it).
pub const MINOR_PACKED16: u16 = 37;
/// The first minor version whose consumer may run D3D12 command lists natively on Metal 4
/// (`cmd12` and the `Ext::ListClosed` family): the producer sends them only when the
/// consumer's hello also sets `hello_flags::D3D12_MTL4`.
pub const MINOR_D3D12_MTL4: u16 = 39;
/// The first minor version whose consumer honours `Ext::PersistPass` (persistent graphics
/// bindings across `BeginPass` and mid-pass unbound `ClearRenderTargetView` /
/// `ClearDepthStencilView` / `Ext::Discard`).
pub const MINOR_PERSIST_PASS: u16 = 40;
/// The first minor version whose consumer honours non-zero `size` in `Cmd::SetConstantBuffer`
/// as the readable slice upper bound (reads past `offset + size` return zeros instead of
/// neighbouring slab bytes; `VMMATE_D3D_DYNCB_RING`).
pub const MINOR_CB_RANGE_SIZE: u16 = 41;

// Every feature minor is one a consumer of this build advertises, and no two share a number.
const _: () = {
    let m = [
        MINOR_BLEND_EXT,
        MINOR_DRAW_INDIRECT,
        MINOR_INDIRECT_COUNT,
        MINOR_INDIRECT_CALL,
        MINOR_D3D12_MTL4,
        MINOR_PERSIST_PASS,
        MINOR_CB_RANGE_SIZE,
        MINOR_PACKED16,
        shaderpack::MINOR,
        MINOR_MESH,
        MINOR_TIMESTAMPS,
        cmd::MINOR_SO12,
        cmd::MINOR_GAMMA,
        cmd::MINOR_VB_SIZES,
        hdr::MINOR,
        MINOR_OCCLUSION,
        vsync::MINOR_VSYNC,
        tiles::MINOR,
        asyncq::MINOR,
    ];
    let mut i = 0;
    while i < m.len() {
        assert!(m[i] <= VERSION_MINOR);
        let mut j = i + 1;
        while j < m.len() {
            assert!(m[i] != m[j]);
            j += 1;
        }
        i += 1;
    }
};

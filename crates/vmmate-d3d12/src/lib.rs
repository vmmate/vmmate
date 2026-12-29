//! vmmate-d3d12: the platform-independent half of VMMate's Direct3D 12 (docs/designs/d3d12.md).
//!
//! - [`caps`]: the capability answers from a contract (`VMMATE_D3D12_CAPS`, b3-dx12-ue5.md).
//! - [`rootsig`]: root signatures, the in-memory model and the serialized `RTS0` form (versions
//!   1.0, 1.1 and 1.2), with the DXBC container `D3D12SerializeRootSignature` returns.
//! - [`psocheck`]: pipeline-state validation as the runtime makes it (`VMMATE_D3D12_VALIDATE=1`,
//!   d3d12-validate.md); root signatures' in [`rootsig`] (`RootSignature::validate`).
//! - [`layout`]: a root signature's parameters as shader-register bindings per stage (descriptor
//!   table ranges with their table offsets resolved, root constants, root descriptors).
//! - [`rootpack`]: a root signature's root record for the root-signature binding model (native
//!   D3D12 lists on Metal 4): parameter offsets, stage visibility, resolved ranges.
//! - [`ranges`]: address ranges to objects: GPU virtual addresses to resources, descriptor handles
//!   to heaps.
//! - [`footprint`]: `GetCopyableFootprints` (placed subresource layouts in buffers).
//! - [`gates`]: `ID3D12CommandQueue::Wait` on one in-order stream (held queue ops, a deadlock model test).
//! - [`views`]: buffer view ranges (raw and structured views as 32-bit words).
//! - [`mesh`]: mesh pipelines: DispatchMesh grid limits, pixel shader inputs against mesh shader
//!   outputs (docs/designs/d3d12-mesh.md).
//! - [`indirect`]: command signatures and `ExecuteIndirect` argument records (validation and
//!   decoding with checked bounds).
//! - [`raster`]: raster state the replay resolves itself (the depth bounds test's D3D12 rules).
//! - [`tiles`]: reserved (tiled) textures: tile shapes, tier-1 packing, tile mappings
//!   (`UpdateTileMappings`, `CopyTileMappings`, `CopyTiles`).
//! - [`psolib`]: `ID3D12PipelineLibrary` description digests and the authenticated blob format.
//! - [`stall`]: the signal waiter's stall decision (slow-compile warning vs. hung/stuck device
//!   removal).
//! - [`qwait`]: queue-thread waits bounded by device removal.
//!
//! The COM objects (device, queues, command lists, resources, heaps, swap chains through our
//! DXGI) are Windows-only and live in `vmmate-d3d` (`com/d3d12`), which builds both DLLs' code
//! into one module so D3D12 shares DXGI, the GPU recorder and the executor with D3D11.

pub mod caps;
pub mod footprint;
pub mod gates;
pub mod indirect;
pub mod layout;
pub mod mesh;
pub mod psolib;
pub mod qwait;
pub mod ranges;
pub mod raster;
pub mod rootpack;
pub mod rootsig;
pub mod stall;
pub mod tiles;
pub mod views;

/// Pipeline-state validation (`VMMATE_D3D12_VALIDATE=1`, d3d12-validate.md).
pub mod psocheck;

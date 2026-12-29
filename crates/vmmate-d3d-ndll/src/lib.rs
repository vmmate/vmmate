//! WOW64-D3D-NATIVE provider (A': docs/designs/d3d-wow64-native.md). The i386 D3D11 and
//! DXGI front runs here as native aarch64 code, owned per device, behind 16-byte i686 COM faces
//! (vmmate-d3d's wow64face) and NDLL ABI v2 (slot 1). The contract is vmmate-d3d-w64abi.
//!
//! Ownership of the modules (two lanes write this crate):
//! - W3b: [table] (the object table and the lock domains), [objects] (the per-kind
//!   payloads), device creation, DXGI, Present, the probe and the vmm_ndll_* exports.
//! - W3a: `ctx` (immediate and deferred contexts, command lists, query Begin/End/GetData),
//!   layout32, the four-phase call skeleton, fpcr. [guest] is W3a's to extend.
//! - Shared: the #[path] block below (one line per vmmate-d3d module; keep them at the crate root
//!   so their crate:: paths resolve and the recorder's cfg(test) helpers stay visible to tests).

pub mod abi;
pub mod budget;
pub mod call;
pub mod calltls;
pub mod common;
pub mod ctx;
pub mod d9arena;
pub mod d9caps;
pub mod d9copy;
pub mod d9create;
pub mod d9dev;
pub mod d9dispatch;
pub mod d9draw;
#[cfg(test)]
#[path = "d9life_tests.rs"]
mod d9life_tests;
pub mod d9misc;
pub mod d9present;
pub mod d9res;
pub mod d9reset;
pub mod d9state;
pub mod device;
pub mod devquery;
#[cfg(test)]
mod diffprog;
pub mod dispatch;
pub mod dxgi;
pub mod exec;
pub mod faces;
pub mod fpcr;
pub mod guest;
pub mod guestheap;
pub mod iids;
pub mod layout32;
pub mod objects;
pub mod queries;
pub mod resource;
pub mod shaders;
pub mod slab;
pub mod states;
pub mod swapchain;
pub mod table;
pub mod views;

// instrumented builds only (scripts/pgo.sh gen): the PGO dump thread, the same file as vmmate-xtajit's
#[cfg(all(vmmate_pgo_gen, target_os = "macos"))]
#[path = "../../vmmate-xtajit/src/pgodump.rs"]
mod pgodump;

// vmmate-d3d's host-portable modules, compiled from its source (Cargo.toml says why).
#[allow(
    dead_code,
    reason = "a vmmate-d3d module compiled in; the provider uses part of it"
)]
#[path = "../../vmmate-d3d/src/allon.rs"]
mod allon;
#[allow(
    dead_code,
    reason = "a vmmate-d3d module compiled in; the provider uses part of it"
)]
#[path = "../../vmmate-d3d/src/bstats.rs"]
mod bstats;
#[allow(
    dead_code,
    reason = "a vmmate-d3d module compiled in; the provider uses part of it"
)]
#[path = "../../vmmate-d3d/src/clearpack.rs"]
mod clearpack;
#[allow(
    dead_code,
    reason = "a vmmate-d3d module compiled in; the provider uses part of it"
)]
#[path = "../../vmmate-d3d/src/d3d11caps.rs"]
pub mod d3d11caps;
#[allow(
    dead_code,
    reason = "a vmmate-d3d module compiled in; the provider uses part of it"
)]
#[path = "../../vmmate-d3d/src/d3d9/mod.rs"]
pub mod d3d9;
#[allow(
    dead_code,
    reason = "a vmmate-d3d module compiled in; the provider uses part of it"
)]
#[path = "../../vmmate-d3d/src/dynpool.rs"]
pub mod dynpool;
#[allow(
    dead_code,
    reason = "a vmmate-d3d module compiled in; the provider uses part of it"
)]
#[path = "../../vmmate-d3d/src/fasthash.rs"]
mod fasthash;
#[allow(
    dead_code,
    reason = "a vmmate-d3d module compiled in; the provider uses part of it"
)]
#[path = "../../vmmate-d3d/src/format.rs"]
pub mod format;
#[allow(
    dead_code,
    reason = "a vmmate-d3d module compiled in; the provider uses part of it"
)]
#[path = "../../vmmate-d3d/src/gamma.rs"]
pub mod gamma;
#[allow(
    dead_code,
    reason = "a vmmate-d3d module compiled in; the provider uses part of it"
)]
#[path = "../../vmmate-d3d/src/gpuident.rs"]
pub mod gpuident;
#[allow(
    dead_code,
    unused_imports,
    reason = "a vmmate-d3d module compiled in; the provider uses part of it"
)]
#[path = "../../vmmate-d3d/src/indirect.rs"]
mod indirect;
#[allow(
    dead_code,
    reason = "a vmmate-d3d module compiled in; the provider uses part of it"
)]
#[path = "../../vmmate-d3d/src/modes.rs"]
pub mod modes;
#[allow(
    dead_code,
    reason = "a vmmate-d3d module compiled in; the provider uses part of it"
)]
#[path = "../../vmmate-d3d/src/pipestats.rs"]
mod pipestats;
#[allow(
    dead_code,
    reason = "a vmmate-d3d module compiled in; the provider uses part of it"
)]
#[path = "../../vmmate-d3d/src/planar.rs"]
mod planar;
#[allow(
    dead_code,
    reason = "a vmmate-d3d module compiled in; the provider uses part of it"
)]
#[path = "../../vmmate-d3d/src/prof.rs"]
mod prof;
#[allow(
    dead_code,
    reason = "a vmmate-d3d module compiled in; the provider uses part of it"
)]
#[path = "../../vmmate-d3d/src/pwait.rs"]
mod pwait;
#[allow(
    dead_code,
    reason = "a vmmate-d3d module compiled in; the provider uses part of it"
)]
#[path = "../../vmmate-d3d/src/readback2.rs"]
mod readback2;
#[allow(
    dead_code,
    reason = "a vmmate-d3d module compiled in; the provider uses part of it"
)]
#[path = "../../vmmate-d3d/src/recorder.rs"]
pub mod recorder;
#[allow(
    dead_code,
    reason = "a vmmate-d3d module compiled in; the provider uses part of it"
)]
#[path = "../../vmmate-d3d/src/resdesc.rs"]
pub mod resdesc;
#[allow(
    dead_code,
    reason = "a vmmate-d3d module compiled in; the provider uses part of it"
)]
#[path = "../../vmmate-d3d/src/retire2.rs"]
pub mod retire2;
#[allow(
    dead_code,
    reason = "a vmmate-d3d module compiled in; the provider uses part of it"
)]
#[path = "../../vmmate-d3d/src/shaderck.rs"]
pub mod shaderck;
#[allow(
    dead_code,
    reason = "a vmmate-d3d module compiled in; the provider uses part of it"
)]
#[path = "../../vmmate-d3d/src/sodecl.rs"]
pub mod sodecl;
#[allow(
    dead_code,
    reason = "a vmmate-d3d module compiled in; the provider uses part of it"
)]
#[path = "../../vmmate-d3d/src/stall.rs"]
mod stall;
#[allow(
    dead_code,
    reason = "a vmmate-d3d module compiled in; the provider uses part of it"
)]
#[path = "../../vmmate-d3d/src/stats.rs"]
mod stats;
#[allow(
    dead_code,
    reason = "a vmmate-d3d module compiled in; the provider uses part of it"
)]
#[path = "../../vmmate-d3d/src/viewdesc.rs"]
pub mod viewdesc;

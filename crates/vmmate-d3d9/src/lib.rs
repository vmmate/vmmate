//! vmmate-d3d9: the platform-independent half of VMMate's Direct3D 9.
//!
//! - [`abi`]: the contract between the shaders produced here and the device that binds
//!   their constants, textures and interpolants.
//! - [`sm`]: D3D9 shader bytecode (vs/ps 1.1-3.0) parsing and translation to DXBC (SM5),
//!   which VMMate's executor translates to MSL like any Direct3D 11 shader.
//! - [`ff`]: the fixed-function pipeline as generated DXBC shaders (keyed by state).
//! - [`d3d8`]: Direct3D 8 -> 9 translation rules (the d3d8 COM layer in vmmate-d3d uses them).
//! - [`tss`]: Direct3D 7 and 8 texture stage states and the z-bias on a D3D9 device
//!   (d3d9-tables.md section I).
//! - [`retired`]: Direct3D 7's retired texture render states, its Get answers and what its
//!   state blocks hold for the stage states and ZBIAS (d3d9-tables.md section J).
//! - [`format`], [`rs`], [`fvf`]: D3DFORMAT, render/sampler state and vertex
//!   declaration mapping onto the executor's (D3D11-shaped) wire structs.
//!
//! Pure Rust, no platform code: it builds into the Windows-side `vmmate_d3d.dll` and runs
//! in host tests (which draw with the real Metal executor).

pub mod abi;
pub mod cpustore;
pub mod d3d8;
pub mod ddraw;
pub mod ff;
pub mod format;
pub mod fvf;
pub mod msaa;
pub mod resource;
pub mod retired;
pub mod rs;
pub mod sm;
pub mod tss;

#[cfg(test)]
mod section_o_tests;

//! DXIL (Shader Model 6.x) for vmmate's Direct3D 12: the container and LLVM 3.7 bitcode
//! reader, the DXIL metadata model, and the DXIL -> Metal Shading Language translator.
//!
//! Pipeline: [`container::Container`] (chunks) -> [`ir::parse_module`] (bitstream ->
//! types / values / functions / metadata) -> [`meta::shader_info`] (entry point, signatures,
//! resources) -> [`msl::translate`] (structured control flow, dx.op lowering, MSL text).
//!
//! All input is untrusted (games ship their own shaders): parsing never panics, allocations
//! are bounded by the input size, and anything not understood is an error, never a guess.
//! Design: docs/designs/dxil.md.

// Panic-free by construction: the workspace builds with panic=abort, so a panic on a game's
// shader would take the game down. No indexing, unwrap/expect, panic! or unchecked arithmetic
// outside tests.
#![cfg_attr(
    not(test),
    deny(
        clippy::indexing_slicing,
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::arithmetic_side_effects
    )
)]

pub mod bitstream;
pub mod cfg;
pub mod container;
pub mod ir;
pub mod meta;
pub mod msl;
pub mod ops;
pub mod print;
pub mod rootsig;

use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// The DXBC-style container is malformed.
    Container(String),
    /// The LLVM bitstream is malformed.
    Bitstream(String),
    /// The LLVM IR records are malformed or use something DXIL does not allow.
    Ir(String),
    /// DXIL metadata or dx.op usage is malformed.
    Malformed(String),
    /// Valid DXIL the translator does not handle (yet).
    Unsupported(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Container(m) => write!(f, "DXIL container: {m}"),
            Error::Bitstream(m) => write!(f, "bitstream: {m}"),
            Error::Ir(m) => write!(f, "IR: {m}"),
            Error::Malformed(m) => write!(f, "malformed DXIL: {m}"),
            Error::Unsupported(m) => write!(f, "unsupported: {m}"),
        }
    }
}

impl std::error::Error for Error {}

impl Error {
    /// The same error with the shader stage named first (`ps: ...`), so a pipeline's failure
    /// log says which of its shaders failed.
    pub fn in_stage(self, kind: container::ShaderKind) -> Self {
        let p = kind.profile();
        match self {
            Error::Container(m) => Error::Container(format!("{p}: {m}")),
            Error::Bitstream(m) => Error::Bitstream(format!("{p}: {m}")),
            Error::Ir(m) => Error::Ir(format!("{p}: {m}")),
            Error::Malformed(m) => Error::Malformed(format!("{p}: {m}")),
            Error::Unsupported(m) => Error::Unsupported(format!("{p}: {m}")),
        }
    }
}

/// A parsed shader: container, module, and metadata.
#[derive(Debug, Clone)]
pub struct Shader {
    pub kind: container::ShaderKind,
    pub module: ir::Module,
    pub info: meta::ShaderInfo,
    pub feature_flags: u64,
    pub digest: container::Digest,
}

/// Parse a DXIL container (as passed to `CreateGraphicsPipelineState`).
pub fn parse(bytes: &[u8]) -> Result<Shader, Error> {
    let c = container::Container::parse(bytes)?;
    let p = c.program()?;
    let module = ir::parse_module(p.bitcode)?;
    let info = meta::shader_info(&module, p.kind)?;
    Ok(Shader {
        kind: p.kind,
        module,
        info,
        feature_flags: c.feature_flags(),
        digest: c.digest,
    })
}

/// Whether `bytes` is a DXIL container (has a `DXIL` part), as opposed to DXBC (SM4/5).
pub fn is_dxil(bytes: &[u8]) -> bool {
    container::Container::parse(bytes)
        .map(|c| c.part(b"DXIL").is_some())
        .unwrap_or(false)
}

pub use msl::{Coverage, Options, Translated, translate};

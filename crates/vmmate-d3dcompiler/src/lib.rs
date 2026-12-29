//! vmmate's d3dcompiler_43 / _46 / _47, the non-compile half in Rust (block B19,
//! docs/designs/d3dcompiler-rust.md).
//!
//! Served in Rust when `VMMATE_D3DCOMPILER=1` (default off: every call then declines to Wine's
//! copy `d3dcompiler_<n>_wine.dll`):
//! - [`reflect`]: D3DReflect, ID3D11ShaderReflection and ID3D12ShaderReflection with constant
//!   buffer, variable and type reflection over RDEF, ISGN/OSGN/PCSG, SHEX/SHDR and STAT;
//! - [`parts`]: D3DGetBlobPart, D3DSetBlobPart, D3DStripShader and the signature and debug-info
//!   getters; [`blob`]: D3DCreateBlob, D3DReadFileToBlob, D3DWriteBlobToFile;
//! - [`compress`]: D3DCompressShaders and D3DDecompressShaders;
//! - [`preprocess`]: D3DPreprocess, a C preprocessor with ID3DInclude.
//!
//! D3DCompile, D3DCompile2, D3DCompileFromFile, D3DAssemble and D3DDisassemble stay Wine's
//! (vkd3d-shader), forwarded by the generated front.
//!
//! Sources of the behaviour: Microsoft's documentation, the DXBC format as published
//! (Microsoft's d3d11TokenizedProgramFormat.hpp and the public chunk write-ups) and Wine's tests
//! (`dlls/d3dcompiler_43/tests`), which state Windows' answers. The differential run compares with
//! Wine's implementation. GPL-3.0-or-later, like vmmate-dxbc
//! whose checksum it uses.

pub mod api;
pub mod blob;
pub mod cache;
pub mod com;
pub mod compile;
pub mod compress;
pub mod container;
pub mod disasm;
mod exports;
pub mod parts;
pub mod preprocess;
pub mod reflect;

/// D3D_COMPILER_VERSION of this build (the module it serves; host tests: 47).
#[cfg(d3dc_module = "d3dcompiler_43")]
pub const VERSION: u32 = 43;
#[cfg(d3dc_module = "d3dcompiler_46")]
pub const VERSION: u32 = 46;
#[cfg(d3dc_module = "d3dcompiler_47")]
pub const VERSION: u32 = 47;

/// `VMMATE_D3DCOMPILER`: serve in Rust unless it is `0` (read once per process; on by default
/// since the all-on build, docs/release/all-on-switches.md).
pub fn enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| switch_on(std::env::var("VMMATE_D3DCOMPILER").ok().as_deref()))
}

fn switch_on(v: Option<&str>) -> bool {
    v != Some("0")
}

#[cfg(test)]
mod switch_tests {
    #[test]
    fn served_in_rust_unless_exactly_0() {
        assert!(super::switch_on(None), "on since the all-on build");
        assert!(super::switch_on(Some("1")));
        assert!(!super::switch_on(Some("0")), "the kill switch");
    }
}

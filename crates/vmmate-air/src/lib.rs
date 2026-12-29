//! vmmate-air: a pure-Rust writer for AIR, the LLVM-bitcode IR that Metal loads from a metallib
//! with newLibraryWithData, so translated shaders can skip Metal's MSL front end (BET-SHADER,
//! stage C1: the writer, container and metadata; nothing in the product calls it yet).
//!
//! - ir: a typed-pointer LLVM IR model and a non-panicking builder.
//! - bitcode: LLVM bitcode in the typed-pointer encoding LLVM 15 writes (Apple's loader rejects
//!   opaque pointers), with the Darwin wrapper.
//! - text: the same module as LLVM 15 textual IR, for review and for the cross-check with LLVM.
//! - metallib: the container writer and a bounds-checked parser (the container walk).
//! - air: AIR conventions (module header, kernel signatures, intrinsics).
//! - golden: kernels with known results for the Mac acceptance test and the start-up self-test.
//!
//! Switch: VMMATE_AIR, read through vmmate_brand (enabled(): unset or anything but
//! "0" is on, "0" is the kill switch). It
//! gates the executor path that C2 adds; C1 itself changes no behaviour.

pub mod air;
pub mod bitcode;
pub mod bitstream;
pub mod dxbc;
pub mod golden;
pub mod ir;
pub mod metallib;
pub mod opt;
pub mod text;

/// Writer version, part of every AIR cache key (stage C4).
pub const WRITER_VERSION: u32 = 3;

/// The VMMATE_AIR switch: on unless set to "0".
pub fn enabled() -> bool {
    switch_on(vmmate_brand::var_os("VMMATE_AIR").as_deref())
}

fn switch_on(v: Option<&std::ffi::OsStr>) -> bool {
    v.is_none_or(|v| v != "0")
}

#[cfg(test)]
mod tests {
    #[test]
    fn switch_defaults_on_and_zero_kills() {
        use std::ffi::OsStr;
        assert!(super::switch_on(None));
        assert!(super::switch_on(Some(OsStr::new("1"))));
        assert!(super::switch_on(Some(OsStr::new(""))));
        assert!(!super::switch_on(Some(OsStr::new("0"))));
    }
}

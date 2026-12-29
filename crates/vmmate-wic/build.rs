// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-wic/LICENSE)
//! Page-aligned sections in the DLL file: Wine then maps the image straight from the file instead
//! of copying it into anonymous memory, so profilers (`sample`/`vmmap`, scripts/wine-share.py)
//! see the code under the DLL's name (reused by wic1: with the default 512-byte alignment our code
//! showed up as "emulated x86 code (JIT)"), and the pages are shared between processes.
fn main() {
    let target = std::env::var("TARGET").unwrap_or_default();
    let x86 = !target.starts_with("aarch64") && !target.starts_with("arm64ec");
    if x86 && target.contains("windows-msvc") {
        println!("cargo:rustc-cdylib-link-arg=/FILEALIGN:4096");
    } else if x86 && target.contains("windows") {
        println!("cargo:rustc-cdylib-link-arg=-Wl,--file-alignment=4096");
    }
}

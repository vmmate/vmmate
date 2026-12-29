// SPDX-License-Identifier: LGPL-2.1-or-later (see LICENSE)
//! Page-aligned sections in the DLL file: Wine then maps the image straight from the file instead
//! of copying it into anonymous memory, so profilers (`sample`/`vmmap`, scripts/wine-share.py)
//! see the code under the DLL's name, and the pages are shared between processes.
//! The module's resources (res/*.res, compiled from Wine's .rc by scripts/c2rust/postprocess.py
//! rule R10) are linked into every face.
fn main() {
    let target = std::env::var("TARGET").unwrap_or_default();
    let x86 = !target.starts_with("aarch64") && !target.starts_with("arm64ec");
    if x86 && target.contains("windows-msvc") {
        println!("cargo:rustc-cdylib-link-arg=/FILEALIGN:4096");
    } else if x86 && target.contains("windows") {
        println!("cargo:rustc-cdylib-link-arg=-Wl,--file-alignment=4096");
    }
    println!("cargo:rerun-if-changed=res");
    if !target.contains("windows") {
        return;
    }
    let dir =
        std::path::Path::new(&std::env::var("CARGO_MANIFEST_DIR").unwrap_or_default()).join("res");
    let mut res: Vec<_> = std::fs::read_dir(&dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        // GNU ld (i686-pc-windows-gnu) links the COFF object made from the .res (`*.x86.o`)
        .filter(|p| {
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or_default();
            if target.starts_with("i686") && target.ends_with("-gnu") {
                name.ends_with(".x86.o")
            } else {
                name.ends_with(".res")
            }
        })
        .collect();
    res.sort();
    for r in res {
        println!("cargo:rerun-if-changed={}", r.display());
        println!("cargo:rustc-cdylib-link-arg={}", r.display());
    }
}

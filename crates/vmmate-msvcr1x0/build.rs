// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-msvcr1x0/LICENSE)
//! One crate, four modules: scripts/build-module.py sets VMMATE_BUILD_MODULE=<module>, which
//! becomes `cfg(vcrt_module = "<module>")` and selects that module's export list (each a subset of
//! Wine's table). Host builds (clippy, tests) default to msvcr120. Page-aligned sections as in
//! vmmate-msvcrt (Wine maps the image from the file, and profilers see the DLL's name).
const MODULES: [&str; 4] = ["msvcr100", "msvcr110", "msvcr120", "vcruntime140"];

fn main() {
    println!("cargo::rerun-if-env-changed=VMMATE_BUILD_MODULE");
    let list = MODULES.map(|m| format!("\"{m}\"")).join(", ");
    println!("cargo::rustc-check-cfg=cfg(vcrt_module, values({list}))");
    let m = std::env::var("VMMATE_BUILD_MODULE").unwrap_or_default();
    let m = if MODULES.contains(&m.as_str()) {
        m
    } else {
        "msvcr120".into()
    };
    println!("cargo::rustc-cfg=vcrt_module=\"{m}\"");
    let target = std::env::var("TARGET").unwrap_or_default();
    let x86 = !target.starts_with("aarch64") && !target.starts_with("arm64ec");
    if x86 && target.contains("windows-msvc") {
        println!("cargo::rustc-cdylib-link-arg=/FILEALIGN:4096");
    } else if x86 && target.contains("windows") {
        println!("cargo::rustc-cdylib-link-arg=-Wl,--file-alignment=4096");
    }
}

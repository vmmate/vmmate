// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-xinput/LICENSE)
//! One crate, five modules: scripts/build-module.py sets VMMATE_BUILD_MODULE=<module>, which
//! becomes `cfg(xinput_module = "<module>")` and selects that module's export list (each must be
//! a subset of Wine's table). Host builds (tests) default to xinput1_4. Page-aligned sections as
//! in vmmate-gdi32 (Wine maps the image from the file).
const MODULES: [&str; 5] = [
    "xinput1_1",
    "xinput1_2",
    "xinput1_3",
    "xinput1_4",
    "xinput9_1_0",
];

fn main() {
    println!("cargo::rerun-if-env-changed=VMMATE_BUILD_MODULE");
    let list = MODULES.map(|m| format!("\"{m}\"")).join(", ");
    println!("cargo::rustc-check-cfg=cfg(xinput_module, values({list}))");
    let m = std::env::var("VMMATE_BUILD_MODULE").unwrap_or_default();
    let m = if MODULES.contains(&m.as_str()) {
        m
    } else {
        "xinput1_4".into()
    };
    println!("cargo::rustc-cfg=xinput_module=\"{m}\"");
    let target = std::env::var("TARGET").unwrap_or_default();
    let x86 = !target.starts_with("aarch64") && !target.starts_with("arm64ec");
    if x86 && target.contains("windows-msvc") {
        println!("cargo::rustc-cdylib-link-arg=/FILEALIGN:4096");
    } else if x86 && target.contains("windows") {
        println!("cargo::rustc-cdylib-link-arg=-Wl,--file-alignment=4096");
    }
}

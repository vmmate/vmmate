//! One crate, three modules: scripts/build-module.py sets VMMATE_BUILD_MODULE=<module>, which
//! becomes `cfg(d3dc_module = "<module>")` and selects that module's export list and behaviour
//! (D3D_COMPILER_VERSION 43, 46 or 47). Host builds (tests) default to d3dcompiler_47.
const MODULES: [&str; 3] = ["d3dcompiler_43", "d3dcompiler_46", "d3dcompiler_47"];

fn main() {
    println!("cargo::rerun-if-env-changed=VMMATE_BUILD_MODULE");
    let list = MODULES.map(|m| format!("\"{m}\"")).join(", ");
    println!("cargo::rustc-check-cfg=cfg(d3dc_module, values({list}))");
    let m = std::env::var("VMMATE_BUILD_MODULE").unwrap_or_default();
    let m = if MODULES.contains(&m.as_str()) {
        m
    } else {
        "d3dcompiler_47".into()
    };
    println!("cargo::rustc-cfg=d3dc_module=\"{m}\"");
}

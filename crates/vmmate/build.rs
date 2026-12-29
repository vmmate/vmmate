use std::path::Path;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=src/engine");
    println!("cargo:rerun-if-env-changed=VMMATE_SHIP");
    println!("cargo:rustc-check-cfg=cfg(crossover_compare)");
    let ship = std::env::var_os("VMMATE_SHIP").is_some_and(|v| v == "1");
    if !ship && Path::new("src/engine/crossover.rs").is_file() {
        println!("cargo:rustc-cfg=crossover_compare");
    }
}

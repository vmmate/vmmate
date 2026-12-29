//! Page-aligned sections in the DLL file (as every module built by scripts/build-module.py): Wine
//! maps the image straight from the file and the pages are shared between processes.
fn main() {
    let target = std::env::var("TARGET").unwrap_or_default();
    let x86 = !target.starts_with("aarch64") && !target.starts_with("arm64ec");
    if x86 && target.contains("windows-msvc") {
        println!("cargo:rustc-cdylib-link-arg=/FILEALIGN:4096");
    } else if x86 && target.contains("windows") {
        println!("cargo:rustc-cdylib-link-arg=-Wl,--file-alignment=4096");
    }
}

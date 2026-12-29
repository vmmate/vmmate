//! i686 Windows: Rust's prebuilt std calls the DWARF unwinder's `_Unwind_Resume`. The Mac's Homebrew
//! mingw-w64 ships the SJLJ libgcc_eh, which lacks it, so the crate defines a never-called stub
//! (`vmmate_sjlj_eh`); Ubuntu's mingw-w64 ships the DWARF libgcc_eh, whose real one must not be
//! defined twice (engine/README.md, "32-bit DLLs and unwinding").
fn main() {
    println!("cargo:rustc-check-cfg=cfg(vmmate_sjlj_eh)");
    println!("cargo:rerun-if-env-changed=CC_i686_pc_windows_gnu");
    if std::env::var("TARGET").as_deref() != Ok("i686-pc-windows-gnu") {
        return;
    }
    let cc =
        std::env::var("CC_i686_pc_windows_gnu").unwrap_or_else(|_| "i686-w64-mingw32-gcc".into());
    let dwarf = std::process::Command::new(&cc)
        .arg("-print-file-name=libgcc_eh.a")
        .output()
        .ok()
        .and_then(|o| std::fs::read(String::from_utf8_lossy(&o.stdout).trim()).ok())
        .is_some_and(|a| !a.windows(19).any(|w| w == b"_Unwind_SjLj_Resume"));
    if !dwarf {
        println!("cargo:rustc-cfg=vmmate_sjlj_eh");
    }
}

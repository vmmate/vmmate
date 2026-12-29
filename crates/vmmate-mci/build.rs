fn main() {
    let target = std::env::var("TARGET").unwrap_or_default();
    // i686 Windows: export DriverProc@20 undecorated, as winmm looks it up by plain name.
    if target == "i686-pc-windows-gnu" {
        println!("cargo:rustc-cdylib-link-arg=-Wl,--kill-at");
    }
    // The string table winmm loads "audio"/"other" from (MCI_RESOURCE_DRIVER), compiled by the
    // target's windres into an object linked into the DLL.
    let windres = match target.as_str() {
        "x86_64-pc-windows-gnu" => "x86_64-w64-mingw32-windres",
        "i686-pc-windows-gnu" => "i686-w64-mingw32-windres",
        "aarch64-pc-windows-gnullvm" => "aarch64-w64-mingw32-windres",
        _ => return,
    };
    println!("cargo:rerun-if-changed=src/mcicda.rc");
    let out = std::path::PathBuf::from(std::env::var("OUT_DIR").unwrap()).join("mcicda-res.o");
    let st = std::process::Command::new(windres)
        .args(["-O", "coff", "-i", "src/mcicda.rc", "-o"])
        .arg(&out)
        .status()
        .unwrap_or_else(|e| {
            panic!("{windres}: {e} (the resource compiler of the target's MinGW toolchain)")
        });
    assert!(st.success(), "{windres} failed");
    println!("cargo:rustc-cdylib-link-arg={}", out.display());
}

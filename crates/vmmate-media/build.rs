fn main() {
    // i686 Windows: export the stdcall entry points (DllGetClassObject@12, ...) undecorated, as
    // COM and regsvr32 look them up by plain name.
    let target = std::env::var("TARGET").unwrap_or_default();
    if target == "i686-pc-windows-gnu" {
        println!("cargo:rustc-cdylib-link-arg=-Wl,--kill-at");
    }
}

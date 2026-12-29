//! The exports this DLL does not implement are forwarders to Wine's uianimation, installed
//! beside it as uianimation_wine.dll (per-export fallback): a module definition file with one
//! `name=uianimation_wine.name` line each, linked into the DLL. The list is Wine's
//! uianimation.spec less the three entries implemented here (DllGetClassObject, DllCanUnloadNow,
//! DllRegisterServer: Wine's registration, then its classes back on this DLL).

const FORWARDED: &[&str] = &["DllUnregisterServer"];

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let target = std::env::var("TARGET").unwrap_or_default();
    if !target.contains("-windows-") {
        return;
    }
    let mut def = String::from("EXPORTS\n");
    for n in FORWARDED {
        def.push_str(&format!("  {n}=uianimation_wine.{n}\n"));
    }
    let out = std::path::PathBuf::from(std::env::var("OUT_DIR").unwrap()).join("forward.def");
    std::fs::write(&out, def).unwrap();
    println!("cargo:rustc-cdylib-link-arg={}", out.display());
}

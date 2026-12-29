//! The vmmate-svchost executable: the service host and the environment's wineboot.exe. The
//! modules live in the library (lib.rs), so the fuzz targets and tests reach the same code.

/// How VMMate recognises this program in a prefix (`services::install_host`), e.g. in a
/// base snapshotted from a `rust` environment that must get Wine's services.exe back.
pub static MARKER: &[u8] = b"vmmate-svchost:service-host";

fn main() {
    std::hint::black_box(MARKER);
    // Installed as the environment's wineboot.exe too: the per-boot step (boot.rs).
    #[cfg(windows)]
    if vmmate_svchost::bootwin::is_boot() {
        std::process::exit(vmmate_svchost::bootwin::main());
    }
    #[cfg(windows)]
    std::process::exit(vmmate_svchost::win::main());
    #[cfg(not(windows))]
    {
        eprintln!("vmmate-svchost runs inside a Windows environment");
        std::process::exit(2);
    }
}

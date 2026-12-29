//! `vmmate-gpu-host`: the native arm64 GPU process of one Wine process
//! (`VMMATE_GPU_PROCESS=1`, crates/vmmate-display/src/gpuproc.rs). winemagic.so starts it
//! with the control socket as fd 3; it serves until the socket closes.

#[cfg(target_os = "macos")]
fn main() {
    // The app's frame directory, screen and profile switches come with the environment.
    eprintln!(
        "vmmate-gpu-host {}: serving process {} ({})",
        std::process::id(),
        std::os::unix::process::parent_id(),
        std::env::consts::ARCH
    );
    // boundary counters (VMMATE_BOUNDARY_STATS=1): the executor's presents, copies and Metal
    // objects, on this process's own boundary: line, marked app=<parent> so scripts join its
    // presents to the app process's line
    // the completeness stats lines of the executors served here say whose they are (app=)
    vmmate_display::statline::set_app_pid(std::os::unix::process::parent_id());
    if vmmate_bstats::unix::open_from_env(vmmate_bstats::module::DISPLAY) {
        vmmate_bstats::unix::set_app_pid(std::os::unix::process::parent_id());
    }
    vmmate_display::gpuproc::serve(3);
}

#[cfg(not(target_os = "macos"))]
fn main() {}

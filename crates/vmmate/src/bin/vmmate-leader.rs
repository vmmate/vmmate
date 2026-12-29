//! `vmmate-leader <freeze trigger> <program> [args...]`: the freeze leader every sandbox instance
//! without an environment host starts with (containment Phase 2; VMMate `leader_proc.rs`).
//! Not for users. It uses nothing of the VMMate library, so it links only libSystem.

#[path = "../leader_proc.rs"]
mod leader_proc;

fn main() -> std::process::ExitCode {
    let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    std::process::ExitCode::from(leader_proc::leader_main(&args) as u8)
}

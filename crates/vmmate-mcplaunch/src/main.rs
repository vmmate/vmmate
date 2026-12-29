//! vmmate-mcplaunch: see the crate docs (lib.rs).

use std::io::Write;
use std::path::{Path, PathBuf};

use vmmate_mcplaunch::Refusal;

fn main() {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let cands = vmmate_mcplaunch::candidates(app_override(), home.as_deref());
    let refused = match vmmate_mcplaunch::find_cli(&cands, &signed) {
        Ok(cli) => exec(&cli),
        Err(refused) => refused,
    };
    let (message, data) = vmmate_mcplaunch::no_app_error(&refused);
    let _ = writeln!(std::io::stderr(), "vmmate-mcplaunch: {message}");
    let stdin = std::io::stdin();
    if let Err(e) =
        vmmate_mcplaunch::serve_errors(stdin.lock(), std::io::stdout().lock(), &message, &data)
    {
        let _ = writeln!(std::io::stderr(), "vmmate-mcplaunch: {e}");
        std::process::exit(1);
    }
}

/// The test hooks (feature `test-hooks`, tests/exec.rs only): VMMATE_APP picks the bundle and the
/// signature check is skipped. Every other build ignores VMMATE_APP and verifies the signature.
#[cfg(feature = "test-hooks")]
fn app_override() -> Option<std::ffi::OsString> {
    let _ = writeln!(std::io::stderr(), "{}", vmmate_mcplaunch::TEST_HOOKS_MARKER);
    std::env::var_os(vmmate_mcplaunch::APP_VAR)
}

#[cfg(not(feature = "test-hooks"))]
fn app_override() -> Option<std::ffi::OsString> {
    None
}

#[cfg(feature = "test-hooks")]
fn signed(_: &Path) -> bool {
    true
}

#[cfg(all(not(feature = "test-hooks"), target_os = "macos"))]
fn signed(bundle: &Path) -> bool {
    vmmate_mcplaunch::verify_signature(bundle)
}

/// Off macOS there is no app to run and no codesign: nothing passes.
#[cfg(all(not(feature = "test-hooks"), not(target_os = "macos")))]
fn signed(_: &Path) -> bool {
    false
}

/// Replaces this process with the app's MCP server (same pid, same stdio, the product's variables
/// dropped, no arguments of ours passed on); returns only when the exec failed, as a refusal.
#[cfg(unix)]
fn exec(cli: &Path) -> Vec<(PathBuf, Refusal)> {
    use std::os::unix::process::CommandExt;
    let err = std::process::Command::new(cli)
        .args(vmmate_mcplaunch::catalog::CLI_ARGS)
        .env_clear()
        .envs(vmmate_mcplaunch::server_env(std::env::vars_os()))
        .exec();
    let _ = writeln!(
        std::io::stderr(),
        "vmmate-mcplaunch: exec {}: {err}",
        cli.display()
    );
    vec![(cli.to_path_buf(), Refusal::BadCli)]
}

#[cfg(not(unix))]
fn exec(cli: &Path) -> Vec<(PathBuf, Refusal)> {
    vec![(cli.to_path_buf(), Refusal::BadCli)]
}

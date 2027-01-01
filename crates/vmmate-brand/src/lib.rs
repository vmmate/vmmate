//! vmmate's names in one place: product name, `VMMATE_` environment prefix, and the `~/.vmmate`
//! data home.
//!
//! Zero dependencies: the controller, the menu-bar app, the GPU executor, and Direct3D DLLs all
//! link it.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// The technical product identifier: command name, symlink, and legacy folder names.
pub const PRODUCT: &str = "vmmate";
/// The product name as people read it.
pub const NAME: &str = "VMMate";
/// Environment variable prefix.
pub const ENV_PREFIX: &str = "VMMATE_";
/// The data home's directory name under the user's home folder.
pub const HOME_DIR: &str = ".vmmate";
/// Free space kept for run records and the recovery journal (D20): below it the controller opens,
/// installs and creates nothing, and the menu-bar app says so instead of looking ready.
pub const DISK_RESERVE: u64 = 1 << 30;
/// The start of the controller's message about it, which the menu-bar app shows as it is.
pub const NO_SPACE: &str = "Not enough free space: ";
/// The variable that overrides the data home.
pub const HOME_VAR: &str = "VMMATE_HOME";

/// Whether `key` is a product variable with this suffix prefix, e.g.
/// `is_product_var("VMMATE_X86_TSO", "X86_")`.
pub fn is_product_var(key: &str, suffix_prefix: &str) -> bool {
    key.strip_prefix(ENV_PREFIX)
        .is_some_and(|s| s.starts_with(suffix_prefix))
}

/// The value of a product variable from the process environment.
pub fn var_os(name: &str) -> Option<OsString> {
    var_os_in(name, |n| std::env::var_os(n))
}

/// [`var_os`] with a given lookup instead of the process environment (pure; tested).
pub fn var_os_in(name: &str, get: impl Fn(&str) -> Option<OsString>) -> Option<OsString> {
    get(name)
}

/// [`std::env::var`] of a product variable ([`var_os`]).
pub fn var(name: &str) -> Result<String, std::env::VarError> {
    var_os(name)
        .ok_or(std::env::VarError::NotPresent)?
        .into_string()
        .map_err(std::env::VarError::NotUnicode)
}

/// Every `VMMATE_*` variable of this process (non-empty suffix), sorted by name.
pub fn product_vars() -> Vec<(String, OsString)> {
    let mut out: Vec<(String, OsString)> = std::env::vars_os()
        .filter_map(|(k, v)| Some((k.into_string().ok()?, v)))
        .filter(|(k, _)| k.strip_prefix(ENV_PREFIX).is_some_and(|s| !s.is_empty()))
        .collect();
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// The user's home folder (`HOME`).
pub fn user_home() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default()
}

/// `VMMATE_HOME` (non-empty).
pub fn home_override() -> Option<PathBuf> {
    var_os(HOME_VAR)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// A path whose last component is a symlink, resolved (the sandbox profile needs real paths).
fn resolve_link(p: PathBuf) -> PathBuf {
    match std::fs::symlink_metadata(&p) {
        Ok(m) if m.file_type().is_symlink() => std::fs::canonicalize(&p).unwrap_or(p),
        _ => p,
    }
}

/// `p` with the links of its existing part resolved: a folder named through a link higher up
/// (`~/.vmmate/cache/x` where `~/.vmmate` is a link) is refused by the sandbox's self-test.
pub fn real_path(p: PathBuf) -> PathBuf {
    for a in p.ancestors() {
        if let (Ok(real), Ok(rest)) = (std::fs::canonicalize(a), p.strip_prefix(a)) {
            // (joining an empty rest would add a trailing slash)
            return if rest.as_os_str().is_empty() {
                real
            } else {
                real.join(rest)
            };
        }
    }
    p
}

/// A release build (`scripts/package.sh` exports `VMMATE_RELEASE_BUILD=1` for a Developer ID
/// package): it refuses to run on an account that holds development data.
pub const RELEASE_BUILD: bool = option_env!("VMMATE_RELEASE_BUILD").is_some();

/// VMMate's own release (`scripts/package.sh` exports `VMMATE_LICENSED_BUILD=1` for our signing
/// team): the trial and the licence key are on. A copy built from the source has neither.
pub const LICENSED_BUILD: bool = option_env!("VMMATE_LICENSED_BUILD").is_some();

/// A data folder that holds development state: the harnesses' `work/` folder or the reference
/// engine `engines/wine-arm64x-wow-ref1`. Never a user's install, and never removed by "Remove
/// vmmate data…".
pub fn is_development_home(home: &Path) -> bool {
    home.join("work").is_dir() || home.join("engines/wine-arm64x-wow-ref1").exists()
}

/// The shared data root under `user_home`: `~/.vmmate` (with a symlink resolved). Engines live
/// here (`<root>/engines`) whatever `VMMATE_HOME` says.
pub fn data_root(user_home: &Path) -> PathBuf {
    resolve_link(user_home.join(HOME_DIR))
}

/// What a release build says on a macOS account that holds vmmate development data, where it
/// refuses to start.
pub const DEVELOPMENT_ACCOUNT: &str = "This macOS account holds VMMate development data (~/.vmmate). A release build of VMMate does not run here, so it never uses or removes that data: use a separate macOS account.";

/// The folder in `~/Applications` that holds app launchers, seen in Finder.
///
/// If `~/Applications` has an entry whose exact name (byte-compared via `read_dir`) is `vmmate`,
/// returns `~/Applications/vmmate` so an existing install keeps its folder and every stored path;
/// otherwise returns `~/Applications/VMMate`.
pub fn launchers_dir(user_home: &Path) -> PathBuf {
    let apps = user_home.join("Applications");
    if let Ok(rd) = std::fs::read_dir(&apps) {
        for entry in rd.flatten() {
            if entry.file_name().as_encoded_bytes() == PRODUCT.as_bytes() {
                return apps.join(PRODUCT);
            }
        }
    }
    apps.join(NAME)
}

/// Whether `a` and `b` are the launcher folder of the same `~/Applications`, in either spelling.
/// Renaming `vmmate` to `VMMate` in Finder keeps the launchers, while the saved paths keep the
/// old case.
pub fn same_launchers_dir(a: &Path, b: &Path) -> bool {
    let ours = |p: &Path| p.file_name().is_some_and(|n| n == PRODUCT || n == NAME);
    a == b || (ours(a) && ours(b) && a.parent() == b.parent())
}

/// What every build says when the account's development data is in another folder and
/// `~/.vmmate` does not lead there: starting would make a second, empty home beside it.
pub const UNLINKED_HOME: &str = "This macOS account keeps VMMate development data in another folder, and ~/.vmmate does not lead there. VMMate does not start, so it never creates a second, empty data folder: make ~/.vmmate a link to that folder first.";

/// The development data folder of `user_home` that `~/.vmmate` does not lead to: a hidden folder
/// with `bases` and the reference engine (scripts/home-guard.sh and scripts/homeguard.py use the
/// same rule). `None` on every account without development data.
pub fn unlinked_home(user_home: &Path) -> Option<PathBuf> {
    let ours = std::fs::canonicalize(user_home.join(HOME_DIR)).ok();
    std::fs::read_dir(user_home)
        .ok()?
        .flatten()
        .filter(|e| e.file_name().as_encoded_bytes().starts_with(b"."))
        .map(|e| e.path())
        .find(|d| {
            d.join("bases").is_dir()
                && d.join("engines/wine-arm64x-wow-ref1").is_dir()
                && std::fs::canonicalize(d).ok() != ours
        })
}

/// [`UNLINKED_HOME`] in every build, or [`DEVELOPMENT_ACCOUNT`] when this is a release build and the account holds development data
/// in `~/.vmmate` (including through a symlink). Every entry point (the menu-bar app, the
/// controller and its CLI) refuses to start then, before anything resolves or creates a data
/// folder.
pub fn release_refusal(user_home: &Path) -> Option<&'static str> {
    if unlinked_home(user_home).is_some() {
        return Some(UNLINKED_HOME);
    }
    refuses_for(user_home, RELEASE_BUILD).then_some(DEVELOPMENT_ACCOUNT)
}

fn refuses_for(user_home: &Path, release: bool) -> bool {
    release && is_development_home(&user_home.join(HOME_DIR))
}

/// The runtime home: the `VMMATE_HOME` override if given, else [`data_root`].
pub fn resolve_home(home_override: Option<PathBuf>, user_home: &Path) -> PathBuf {
    match home_override {
        Some(p) => real_path(p),
        None => data_root(user_home),
    }
}

/// The runtime home for this process (its environment and `HOME`).
pub fn default_home() -> PathBuf {
    resolve_home(home_override(), &user_home())
}

#[cfg(test)]
mod tests;

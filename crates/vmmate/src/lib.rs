//! vmmate (crate `vmmate` until rename phase R2): an agent-first Windows app runtime for Apple Silicon.
//! Security first: every engine process runs inside a deny-by-default sandbox.

/// Write a line to stderr, ignoring I/O errors (such as EPIPE when the MCP client closed its
/// stderr pipe). With `panic = "abort"`, std's `eprintln!` would abort the controller before it
/// can stop live environments.
#[allow(
    unused_macros,
    reason = "shadows std::eprintln! across every module in this crate"
)]
macro_rules! eprintln {
    () => {{
        use ::std::io::Write as _;
        let _ = ::std::writeln!(::std::io::stderr());
    }};
    ($($arg:tt)*) => {{
        use ::std::io::Write as _;
        let _ = ::std::writeln!(::std::io::stderr(), $($arg)*);
    }};
}

/// Write a line to stdout, ignoring I/O errors (such as EPIPE when the reader has gone).
#[allow(
    unused_macros,
    reason = "shadows std::println! across every module in this crate"
)]
macro_rules! println {
    () => {{
        use ::std::io::Write as _;
        let _ = ::std::writeln!(::std::io::stdout());
    }};
    ($($arg:tt)*) => {{
        use ::std::io::Write as _;
        let _ = ::std::writeln!(::std::io::stdout(), $($arg)*);
    }};
}

/// Write to stderr without a trailing newline, ignoring I/O errors.
#[allow(
    unused_macros,
    reason = "shadows std::eprint! across every module in this crate"
)]
macro_rules! eprint {
    ($($arg:tt)*) => {{
        use ::std::io::Write as _;
        let _ = ::std::write!(::std::io::stderr(), $($arg)*);
    }};
}

/// Write to stdout without a trailing newline, ignoring I/O errors.
#[allow(
    unused_macros,
    reason = "shadows std::print! across every module in this crate"
)]
macro_rules! print {
    ($($arg:tt)*) => {{
        use ::std::io::Write as _;
        let _ = ::std::write!(::std::io::stdout(), $($arg)*);
    }};
}

pub mod agent;
pub mod agents;
pub mod alwaysoffline;
pub mod appdefaults;
pub mod apps;
pub mod baserefresh;
pub mod comcompat;
pub mod coremsg;
pub mod crash;
pub mod crashbridge;
pub mod crashnotice;
pub mod ctl;
pub mod dataroots;
pub mod dcomp;
pub mod devsign;
pub mod diag;
pub mod dispmodes;
pub mod edgeac;
pub mod egress;
pub mod engine;
pub mod env;
pub mod envhost;
pub mod error;
pub mod fetch;
pub mod filedialogs;
pub mod fontindex;
pub mod fontpaths;
pub mod gap;
pub mod gate;
pub mod gpuid;
pub mod grants;
pub mod guestfs;
pub mod helperproc;
pub mod helpersig;
pub mod hivesnap;
pub mod hostcap;
pub mod hostcrash;
pub mod hostfaces;
pub mod hostfonts;
pub mod hostid;
pub mod hostprobe;
pub mod hostroots;
pub mod icu;
pub mod importcheck;
pub mod inno;
pub mod kbdlayout;
pub mod layers;
pub mod leader;
mod leader_proc;
pub mod licence;
pub mod locate;
pub mod lockfile;
pub mod logcap;
pub mod maccrash;
pub mod macsteam;
pub mod mapped;
pub mod mci;
pub mod mcp;
pub mod media;
pub mod menutree;
pub mod monort;
pub mod ntexit;
pub mod pads;
pub mod pecopies;
pub mod policy;
pub mod present;
pub mod profile;
pub mod pty;
pub mod recipe;
pub mod recipebase;
pub mod run;
pub mod runtime;
pub mod rustmods;
pub mod samebuiltins;
pub mod serial;
pub mod services;
pub mod setup;
pub mod shadercache;
pub mod shellwin;
pub mod srvdir;
pub(crate) mod starter;
pub mod steamlogin;
pub mod store;
pub mod symbolfont;
pub mod toolset;
pub mod trial;
pub mod uianim;
pub mod urlbroker;
pub mod usage;
pub mod util;
pub mod vcrtpair;
pub mod verify;
pub mod warm;
pub mod winclasses;
pub mod winfonts;
pub mod xvol;

use std::path::{Path, PathBuf};

/// Runtime home: `VMMATE_HOME`, else `~/.vmmate` (`vmmate_brand::default_home`).
pub fn default_home() -> PathBuf {
    vmmate_brand::default_home()
}

/// Helper builds: `VMMATE_HELPER_X86` / `VMMATE_HELPER_X64`, next to this binary
/// (`vmmate-helper-x86.exe`, `vmmate-helper-x64.exe`), or the dev cross-build output;
/// the service host likewise (`VMMATE_SVCHOST`, `vmmate-svchost-x64.exe`) and the desktop
/// process (`VMMATE_DESKTOP`, `vmmate-desktop-x64.exe`); for native arm64 engines the
/// aarch64-windows builds (`VMMATE_HELPER_ARM64`, `VMMATE_SVCHOST_ARM64`,
/// `VMMATE_DESKTOP_ARM64`, `*-arm64.exe`, or `target/aarch64-pc-windows-gnullvm`).
pub fn find_helpers() -> runtime::Helpers {
    let find = |env: &str, file: &str, triple: &str, built: &str| -> Option<PathBuf> {
        if let Some(p) = std::env::var_os(env) {
            return Some(PathBuf::from(p));
        }
        let exe = std::env::current_exe().ok()?;
        let dir = exe.parent()?;
        // The binary's own directory, then (a link to the binary, e.g. a harness copy's
        // target/release/vmmate) the directory it resolves to: macOS's current_exe is the path
        // it was started by, and the dev cross-builds sit next to the real target directory.
        let real = std::fs::canonicalize(&exe).ok();
        let real_dir = real.as_deref().and_then(Path::parent);
        // vmmate.app: Contents/Resources/windows/<triple>/<built>, with the siblings the
        // controller copies next to each helper (capture and Direct3D DLLs); docs/designs/packaging.md.
        let bundled = real_dir.map(|d| d.join(format!("../Resources/windows/{triple}/{built}")));
        let dev = |d: &Path| {
            [
                d.join(format!("../{triple}/release/{built}")),
                d.join(format!("../../{triple}/release/{built}")),
            ]
        };
        [Some(dir.join(file)), bundled]
            .into_iter()
            .flatten()
            .chain(dev(dir))
            .chain(real_dir.filter(|r| *r != dir).into_iter().flat_map(dev))
            .find(|p| p.is_file())
            .and_then(|p| std::fs::canonicalize(p).ok())
    };
    let pick = |env: &str, file: &str, triple: &str| find(env, file, triple, "vmmate-helper.exe");
    runtime::Helpers {
        svchost: find(
            "VMMATE_SVCHOST",
            "vmmate-svchost-x64.exe",
            "x86_64-pc-windows-gnu",
            "vmmate-svchost.exe",
        ),
        desktop: find(
            "VMMATE_DESKTOP",
            "vmmate-desktop-x64.exe",
            "x86_64-pc-windows-gnu",
            "vmmate-desktop.exe",
        ),
        warm: find(
            "VMMATE_WARM",
            "vmmate-warm-x64",
            "x86_64-apple-darwin",
            "vmmate-warm",
        ),
        x86: pick(
            "VMMATE_HELPER_X86",
            "vmmate-helper-x86.exe",
            "i686-pc-windows-gnu",
        ),
        x64: pick(
            "VMMATE_HELPER_X64",
            "vmmate-helper-x64.exe",
            "x86_64-pc-windows-gnu",
        ),
        a64: pick(
            "VMMATE_HELPER_ARM64",
            "vmmate-helper-arm64.exe",
            "aarch64-pc-windows-gnullvm",
        ),
        svchost_a64: find(
            "VMMATE_SVCHOST_ARM64",
            "vmmate-svchost-arm64.exe",
            "aarch64-pc-windows-gnullvm",
            "vmmate-svchost.exe",
        ),
        desktop_a64: find(
            "VMMATE_DESKTOP_ARM64",
            "vmmate-desktop-arm64.exe",
            "aarch64-pc-windows-gnullvm",
            "vmmate-desktop.exe",
        ),
        // vmmate-warm for native arm64 engines: only its `--gpu` check (no Rosetta to warm).
        warm_a64: find(
            "VMMATE_WARM_ARM64",
            "vmmate-warm-arm64",
            "aarch64-apple-darwin",
            "vmmate-warm",
        ),
        x64_foreign: None,
        x86_foreign: None,
    }
}

const NO_CROSSOVER_MSG: &str = "this build has no CrossOver comparison backend";

fn engine_for(
    home: &Path,
    name: Option<&str>,
    has_crossover: bool,
) -> std::result::Result<Box<dyn engine::Engine>, &'static str> {
    let _ = has_crossover;
    match name {
        #[cfg(crossover_compare)]
        Some("crossover") if has_crossover => {
            Ok(Box::new(engine::crossover::CrossOver::from_env()))
        }
        Some("crossover") => Err(NO_CROSSOVER_MSG),
        // comparison baseline only (compat-v1): plain WineHQ Wine under Rosetta
        Some("winehq") => Ok(Box::new(engine::winehq::WineHq::from_env(home))),
        _ => Ok(Box::new(engine::openwine::OpenWine::from_env(home))),
    }
}

/// Engine from `VMMATE_ENGINE`: `openwine` (default, the product engine) or `winehq` (plain
/// WineHQ Wine, to compare results with). `crossover` runs the same tests in an installed
/// CrossOver; it needs a build with that backend, which the published source does not have.
pub fn engine_from_env(home: &std::path::Path) -> Box<dyn engine::Engine> {
    let val = std::env::var("VMMATE_ENGINE").ok();
    match engine_for(home, val.as_deref(), cfg!(crossover_compare)) {
        Ok(e) => e,
        Err(msg) => {
            eprintln!("vmmate: {msg}");
            std::process::exit(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crossover_engine_is_refused_without_backend() {
        let home = Path::new("/tmp/vmmate-engine-test");
        let err = engine_for(home, Some("crossover"), false)
            .err()
            .expect("crossover must be refused when the backend is absent");
        assert_eq!(err, NO_CROSSOVER_MSG);
        assert_eq!(
            engine_for(home, Some("winehq"), false).unwrap().name(),
            "winehq"
        );
        assert_eq!(
            engine_for(home, Some("openwine"), false).unwrap().name(),
            "openwine"
        );
        assert_eq!(engine_for(home, None, false).unwrap().name(), "openwine");
    }
}

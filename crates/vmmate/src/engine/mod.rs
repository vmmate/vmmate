//! The engine boundary. Adapters describe *what* to run (program, args, env) and where
//! environments live; they never spawn anything themselves. Spawning, confinement and
//! lifecycle stay in `runtime` + `policy`, so every adapter gets the same sandbox
//! (eng review D12). CrossOver is the first adapter; open Wine (slice 2a) is next.

#[cfg(crossover_compare)]
pub mod crossover {
    include!("crossover.rs");
}
pub mod openwine;
pub mod winehq;

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use crate::error::Result;

/// A command an adapter wants run inside the sandbox.
#[derive(Debug, Clone)]
pub struct EngineCmd {
    pub program: PathBuf,
    pub args: Vec<OsString>,
    pub env: Vec<(String, OsString)>,
}

pub trait Engine: Send + Sync {
    fn name(&self) -> &'static str;
    /// Read-only engine install that the sandbox exposes.
    fn install_root(&self) -> &Path;
    /// What `dosdevices/z:` must point at for the engine to launch, if anything.
    fn z_drive(&self) -> Option<PathBuf>;
    /// Path of a named base environment (e.g. `win64-ref1-full`).
    fn base_dir(&self, base: &str) -> Result<PathBuf>;
    /// Where the clone for `env_id` lives.
    fn env_dir(&self, env_id: &str) -> PathBuf;
    /// Run a Windows program (DOS path) in the environment and wait for it.
    fn run_cmd(&self, env_id: &str, env_dir: &Path, exe_dos: &str, args: &[OsString]) -> EngineCmd;
    /// Run a Windows program directly against the prefix, bypassing any launcher that
    /// serializes per bottle. Used for the helper while an app is running.
    fn exec_cmd(&self, env_dir: &Path, exe_dos: &str, args: &[OsString]) -> EngineCmd;
    /// If one of these windows (helper `windows` output) is an engine gate that must
    /// not be clicked through, return its description.
    fn blocking_dialog(&self, windows: &serde_json::Value) -> Option<String>;
    /// Command that initializes a brand-new base prefix (wineboot), if the engine
    /// manages its own bases.
    fn init_cmd(&self, _prefix: &Path) -> Option<EngineCmd> {
        None
    }
    /// Where engine-managed bases live (None: bases come from elsewhere, e.g. CrossOver).
    /// The controller's records of bases (identity, guards, fonts, recipes) stay here even for a
    /// base on a data root.
    fn bases_root(&self) -> Option<PathBuf> {
        None
    }
    /// The folder base `base` lives in and is built in: a data root's `bases` folder for a base
    /// the mapping lists (`dataroots`, VMMATE_DATA_ROOTS), else `bases_root`.
    fn base_parent(&self, _base: &str) -> Result<Option<PathBuf>> {
        Ok(self.bases_root())
    }
    /// Where a new environment of `base` is cloned, and the data root that is on (None: the
    /// engine's own place, `env_dir`).
    fn new_env_dir(&self, env_id: &str, _base: &str) -> Result<(PathBuf, Option<String>)> {
        Ok((self.env_dir(env_id), None))
    }
    /// The prefix of an environment recorded on data root `root`. An error (the switch is off,
    /// the root is not mounted or fails its checks) never falls back to `env_dir`.
    fn data_root_env_dir(&self, env_id: &str, root: &str) -> Result<PathBuf> {
        Err(crate::error::Error::NotFound(format!(
            "environment {env_id} is on data root {root}, which engine {} does not have",
            self.name()
        )))
    }
    /// The data-root mapping, when the switch is on.
    fn data_roots(&self) -> Option<&crate::dataroots::DataRoots> {
        None
    }
    /// Wait for the environment's wineserver to exit by itself, which is when Wine
    /// flushes the registry to disk (`wineserver -w`). None: not supported.
    fn wait_cmd(&self, _env_dir: &Path) -> Option<EngineCmd> {
        None
    }
    /// Whether VMMate chooses which Wine services an environment of this engine starts
    /// (`services::Profile`). False: the engine's own bottle configuration stays.
    fn configures_services(&self) -> bool {
        false
    }
    /// Stop every process of the environment (wineserver -k).
    fn stop_cmd(&self, env_dir: &Path) -> EngineCmd;
    /// Start the environment's server on its own, persisting `persist_s` seconds after its
    /// last user process (`wineserver -p<n>`), for a warm session. None: no warm sessions.
    fn server_cmd(&self, _env_dir: &Path, _persist_s: u64) -> Option<EngineCmd> {
        None
    }
    /// The winemagic headless display driver shipped with this engine, as (64-bit, 32-bit)
    /// PE paths. Environments get it in system32/syswow64; None: not available.
    fn display_driver(&self) -> Option<(PathBuf, PathBuf)> {
        None
    }
    /// The engine's builtin PE DLL directory for 64-bit (`x64`) or 32-bit images, searched
    /// after the prefix's System32 by the import check.
    fn builtin_dll_dir(&self, _x64: bool) -> Option<PathBuf> {
        None
    }
    /// Whether the engine's Mac driver holds the clipboard's direction (`VMMATE_DEVICES`,
    /// design 1.5): only then may a Mac-to-Windows-only clipboard grant open the pasteboard,
    /// which is one service for both directions. False: unknown, so the narrow grant opens
    /// nothing.
    fn clipboard_direction_gate(&self) -> bool {
        false
    }
    /// Whether the engine ships Game Mode's loader bundle and its `wine-game` link (
    /// runtime.rs `apply_gamemode`): only then can a run turn Game Mode on, so only then does the
    /// profile name GameController's services. False: unknown.
    fn game_loader_gate(&self) -> bool {
        false
    }
    /// Whether the engine's crypt32 reads the controller's trust roots file
    /// (`VMMATE_ROOTS_FILE`, hostroots.rs). False: its Windows apps find no root certificates,
    /// since the profile denies the Security framework's securityd.
    fn roots_file_gate(&self) -> bool {
        false
    }
    /// The engine's hive snapshot builder (`vmmate-server --hive-snapshot`, hivesnap.rs):
    /// None when the engine has no native registry server.
    fn hive_snapshot_tools(&self) -> Option<crate::hivesnap::Tools> {
        None
    }
    /// Whether a process image path (proc_pidpath) is one of this engine's executables;
    /// gates every kill of engine processes found by working directory.
    fn owns_image(&self, exe: &Path) -> bool {
        exe.starts_with(crate::policy::real_path(self.install_root()))
    }
    /// Whether the engine is a native arm64 build (docs/designs/arm64-wine.md): no Rosetta
    /// translation to warm, `aarch64-windows` PE modules, no 32-bit side.
    fn native_arm64(&self) -> bool {
        false
    }
    /// Whether the engine has a driver for visible macOS windows (winemac.drv), which
    /// `display: "desktop"` needs. Native arm64 engines build it only on request
    /// (engine/build-arm64.sh VMM_WINEMAC / VMM_WOW64).
    fn has_desktop_display(&self) -> bool {
        true
    }
    /// Check the engine is installed and usable.
    fn check(&self) -> Result<()>;
    /// Why this engine, as configured, must start nothing (None: it may). The confined spawner
    /// asks before every run, helper, stop and boot, so a configuration `check` refuses also
    /// starts nothing in an environment that already exists.
    fn start_refusal(&self) -> Option<String> {
        None
    }
}

/// Map a `C:\...` DOS path to the host path inside an environment, refusing anything
/// that is not on drive C: or that climbs with `..`.
pub fn dos_to_host(env_dir: &Path, dos: &str) -> Result<PathBuf> {
    use crate::error::Error;
    let d = dos.trim();
    let rest = d
        .strip_prefix("C:\\")
        .or_else(|| d.strip_prefix("c:\\"))
        .ok_or_else(|| {
            Error::PolicyViolation(format!("only C:\\ paths are allowed, got {dos:?}"))
        })?;
    let mut out = env_dir.join("drive_c");
    for part in rest.split(['\\', '/']) {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." || part.contains(':') {
            return Err(Error::PolicyViolation(format!(
                "path component {part:?} not allowed in {dos:?}"
            )));
        }
        out.push(part);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dos_paths_map_into_drive_c_only() {
        let e = Path::new("/envs/x");
        assert_eq!(
            dos_to_host(e, "C:\\Sample Settings\\sample-settings.exe").unwrap(),
            PathBuf::from("/envs/x/drive_c/Sample Settings/sample-settings.exe")
        );
        assert_eq!(
            dos_to_host(e, "c:\\a\\.\\b").unwrap(),
            PathBuf::from("/envs/x/drive_c/a/b")
        );
        assert!(dos_to_host(e, "Z:\\etc\\hosts").is_err());
        assert!(dos_to_host(e, "C:\\..\\..\\etc").is_err());
        assert!(dos_to_host(e, "C:\\a\\D:\\b").is_err());
        assert!(dos_to_host(e, "/etc/hosts").is_err());
    }
}

//! Plain upstream WineHQ Wine (the macOS wine-devel build) as a comparison-only engine
//! (compat-v1, docs/compat/compat-v1.md): `wine <exe>` with WINEPREFIX set, Wine's own
//! defaults (winemac.drv windows, Wine's services), the same vmmate sandbox and tools as the
//! CrossOver comparison adapter. Never a product engine: it runs x86_64 under Rosetta, which
//! CLAUDE.md allows only for frozen comparison baselines.
//!
//! `VMMATE_WINEHQ_APP`: the unpacked `Wine Devel.app` (bin/ under Contents/Resources/wine).
//! `VMMATE_WINEHQ_PREFIXES`: where bases (prefixes made by `wineboot -i`, which installs the
//! build's bundled Wine Mono and Gecko as for any WineHQ user) and the
//! environments' clones (`vmmate-<id>`) live.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use super::{Engine, EngineCmd};
use crate::error::{Error, Result};

pub struct WineHq {
    app: PathBuf,
    prefixes: PathBuf,
}

impl WineHq {
    pub fn from_env(home: &Path) -> Self {
        let work = home.join("work/compat-v1");
        let app = std::env::var_os("VMMATE_WINEHQ_APP")
            .map(PathBuf::from)
            .unwrap_or_else(|| work.join("winehq/Wine Devel.app"));
        let prefixes = std::env::var_os("VMMATE_WINEHQ_PREFIXES")
            .map(PathBuf::from)
            .unwrap_or_else(|| work.join("winehq-prefixes"));
        Self { app, prefixes }
    }

    fn wine_root(&self) -> PathBuf {
        self.app.join("Contents/Resources/wine")
    }

    fn cmd(&self, prefix: &Path, exe_dos: &str, args: &[OsString], debug: &str) -> EngineCmd {
        let mut a: Vec<OsString> = vec![exe_dos.into()];
        a.extend(args.iter().cloned());
        EngineCmd {
            program: self.wine_root().join("bin/wine"),
            args: a,
            env: vec![
                ("WINEPREFIX".into(), prefix.as_os_str().to_os_string()),
                ("WINEDEBUG".into(), debug.into()),
            ],
        }
    }
}

impl Engine for WineHq {
    fn name(&self) -> &'static str {
        "winehq"
    }

    fn install_root(&self) -> &Path {
        &self.app
    }

    /// z: is the Wine bundle, as CrossOver's adapter does with its app: Wine finds its shared
    /// Wine Mono and Gecko (share/wine) through a DOS path, which needs a drive over them.
    fn z_drive(&self) -> Option<PathBuf> {
        Some(self.app.clone())
    }

    fn base_dir(&self, base: &str) -> Result<PathBuf> {
        if base.is_empty()
            || base.contains('/')
            || base.starts_with('.')
            || base.starts_with("vmmate-")
        {
            return Err(Error::InvalidArgument(format!(
                "invalid WineHQ base prefix name {base:?}"
            )));
        }
        let p = self.prefixes.join(base);
        if !p.join("system.reg").is_file() {
            return Err(Error::NotFound(format!(
                "WineHQ prefix {base:?} at {} (make it with wineboot -i)",
                p.display()
            )));
        }
        Ok(p)
    }

    fn env_dir(&self, env_id: &str) -> PathBuf {
        self.prefixes.join(format!("vmmate-{env_id}"))
    }

    fn run_cmd(
        &self,
        _env_id: &str,
        env_dir: &Path,
        exe_dos: &str,
        args: &[OsString],
    ) -> EngineCmd {
        self.cmd(env_dir, exe_dos, args, "-all,err+all")
    }

    fn exec_cmd(&self, env_dir: &Path, exe_dos: &str, args: &[OsString]) -> EngineCmd {
        self.cmd(env_dir, exe_dos, args, "-all")
    }

    fn blocking_dialog(&self, _windows: &serde_json::Value) -> Option<String> {
        None
    }

    fn wait_cmd(&self, env_dir: &Path) -> Option<EngineCmd> {
        Some(EngineCmd {
            program: self.wine_root().join("bin/wineserver"),
            args: vec!["-w".into()],
            env: vec![("WINEPREFIX".into(), env_dir.as_os_str().to_os_string())],
        })
    }

    fn stop_cmd(&self, env_dir: &Path) -> EngineCmd {
        EngineCmd {
            program: self.wine_root().join("bin/wineserver"),
            args: vec!["-k".into()],
            env: vec![("WINEPREFIX".into(), env_dir.as_os_str().to_os_string())],
        }
    }

    fn check(&self) -> Result<()> {
        let wine = self.wine_root().join("bin/wine");
        if !wine.is_file() {
            return Err(Error::EngineMissing(format!(
                "WineHQ wine not found at {}",
                wine.display()
            )));
        }
        if !self.prefixes.is_dir() {
            return Err(Error::EngineMissing(format!(
                "WineHQ prefixes dir not found at {}",
                self.prefixes.display()
            )));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn w() -> WineHq {
        WineHq {
            app: "/w/Wine Devel.app".into(),
            prefixes: "/p".into(),
        }
    }

    #[test]
    fn runs_plain_wine_with_the_environment_as_prefix() {
        let c = w().run_cmd(
            "abc",
            Path::new("/p/vmmate-abc"),
            "C:\\a.exe",
            &["x".into()],
        );
        assert_eq!(
            c.program,
            PathBuf::from("/w/Wine Devel.app/Contents/Resources/wine/bin/wine")
        );
        assert_eq!(
            c.args,
            vec![OsString::from("C:\\a.exe"), OsString::from("x")]
        );
        assert!(
            c.env
                .contains(&("WINEPREFIX".into(), OsString::from("/p/vmmate-abc")))
        );
        assert_eq!(w().env_dir("abc"), PathBuf::from("/p/vmmate-abc"));
    }

    #[test]
    fn base_names_cannot_escape_or_target_clones() {
        for bad in ["", "../x", "a/b", ".h", "vmmate-1"] {
            assert!(w().base_dir(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn stop_targets_only_this_prefix() {
        let c = w().stop_cmd(Path::new("/p/vmmate-abc"));
        assert_eq!(c.args, vec![OsString::from("-k")]);
        assert_eq!(
            c.env,
            vec![("WINEPREFIX".into(), OsString::from("/p/vmmate-abc"))]
        );
    }
}

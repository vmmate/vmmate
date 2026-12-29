//! Runtime layer bases (docs/designs/no-bottles.md §3.4): the default Windows base with the
//! Microsoft Visual C++ 2015-2022 runtime already in it, so new app environments are cloned
//! (APFS, ms) from a base that has it, and the first launch of a VC++ app adds no install.
//!
//! A layer is built once per Mac (`vmmate setup vcrun`, started in the background after
//! `vmmate setup windows`), from the pinned installers of `fetch.rs`'s catalogue only. Layers
//! stack in one fixed order (`vcrun`, then `dotnet48`), so there are at most a few bases. A
//! layer remembers what it was built from (the base's `system.reg` stamp and the engine build);
//! when the base is refreshed or the engine changes, the layer is stale and is not used until it
//! is rebuilt. .NET Framework 4.8 has no approved pin yet: its layer is behind
//! `VMMATE_RUNTIMES_EXTRA=1` and refuses to build while the catalogue lacks it.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::error::{Error, Result};

/// One layer: a name suffix and the catalogue dependencies it installs, in order.
#[derive(Debug, Clone, Copy)]
pub struct Layer {
    pub id: &'static str,
    pub deps: &'static [&'static str],
    /// Built only with `VMMATE_RUNTIMES_EXTRA=1` (off by default: EULAs are accepted on the
    /// person's Mac for .NET / DirectX June 2010).
    pub extra: bool,
}

pub const VCRUN: Layer = Layer {
    id: "vcrun",
    deps: &["vcredist-x64", "vcredist-x86"],
    extra: false,
};

pub const DOTNET48: Layer = Layer {
    id: "dotnet48",
    deps: &["dotnet48"],
    extra: true,
};

/// The fixed stacking order.
pub const ORDER: [Layer; 2] = [VCRUN, DOTNET48];

/// `VMMATE_RUNTIMES_EXTRA=1`: .NET Framework 4.8 and the DirectX June 2010 subset may be planned
/// (off by default; .NET has nothing in the catalogue yet). It also offers fetch.rs's `extra`
/// dependencies (DirectX June 2010, XNA 4.0, OpenAL, PhysX legacy; pins pending, runtimes-auto).
pub fn extra_runtimes_enabled() -> bool {
    std::env::var("VMMATE_RUNTIMES_EXTRA").is_ok_and(|v| v == "1")
}

pub fn layer(id: &str) -> Option<Layer> {
    ORDER.into_iter().find(|l| l.id == id)
}

/// The base name of `base` with `layers` (sorted into the fixed order): `win64-ref1-full-vcrun`.
pub fn layered_name(base: &str, layers: &[&str]) -> String {
    let mut n = base.to_string();
    for l in ORDER {
        if layers.contains(&l.id) {
            n.push('-');
            n.push_str(l.id);
        }
    }
    n
}

/// What a layer was built from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Marker {
    pub from: String,
    pub layers: Vec<String>,
    /// `system.reg`'s (size, mtime) of the base it was cloned from.
    pub base_stamp: (u64, i64),
    pub engine_build: u64,
    /// [`crate::profile::engine_identity`]: an engine without a BUILD number (0) still
    /// rebuilds the layer when it changes.
    pub engine: String,
}

/// `VMMATE_NO_LAYER_BUILD=1`: no layer is built in the background and none is used for new
/// app environments (today's base).
pub fn layers_enabled() -> bool {
    !std::env::var("VMMATE_NO_LAYER_BUILD").is_ok_and(|v| v == "1")
}

fn layers_dir(home: &Path) -> PathBuf {
    home.join("bases").join(".layers")
}

fn marker_path(home: &Path, name: &str) -> PathBuf {
    layers_dir(home).join(format!("{name}.json"))
}

/// For the automatic base refresh (baserefresh.rs), which refreshes a layered base in place
/// like any other (its freshness keys on the base's system.reg and the Wine.app identity,
/// neither of which a PE-only engine update changes): `name`'s build lock when it is a layered
/// base, so no layer build replaces it during the refresh; Busy while one runs.
pub(crate) fn hold_if_layer(home: &Path, name: &str) -> Result<Option<BuildLock>> {
    if !std::fs::symlink_metadata(marker_path(home, name)).is_ok_and(|m| m.is_file()) {
        return Ok(None);
    }
    BuildLock::take(home, name).map(Some)
}

/// The base's `system.reg` stamp, never through a link.
pub fn base_stamp(home: &Path, base: &str) -> Option<(u64, i64)> {
    use std::os::unix::fs::MetadataExt;
    let m = std::fs::symlink_metadata(home.join("bases").join(base).join("system.reg")).ok()?;
    m.is_file().then(|| (m.len(), m.mtime()))
}

fn read_marker(home: &Path, name: &str) -> Option<Marker> {
    use std::io::Read as _;
    use std::os::unix::fs::OpenOptionsExt;
    let f = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(marker_path(home, name))
        .ok()?;
    let mut v = vec![];
    f.take(4096).read_to_end(&mut v).ok()?;
    serde_json::from_slice(&v).ok()
}

/// Whether layered base `name` exists and is fresh: built from `base` as it is now, on this
/// engine (`engine`: [`crate::profile::engine_identity`]).
pub fn fresh(home: &Path, base: &str, name: &str, engine: &str) -> bool {
    let Some(m) = read_marker(home, name) else {
        return false;
    };
    let dir = home.join("bases").join(name);
    std::fs::symlink_metadata(&dir).is_ok_and(|m| m.is_dir())
        && m.from == base
        && Some(m.base_stamp) == base_stamp(home, base)
        && m.engine == engine
}

/// Whether the default Visual C++ layer still needs the person's agreement before it can be built.
pub fn consent_needed(home: &Path, base: &str, engine: &str) -> bool {
    consent_needed_with(home, base, engine, layers_enabled())
}

fn consent_needed_with(home: &Path, base: &str, engine: &str, enabled: bool) -> bool {
    enabled
        && !fresh(home, base, &layered_name(base, &[VCRUN.id]), engine)
        && !vmmate_store::consent::agreed(home, vmmate_store::consent::Component::VisualCpp)
}

/// The base a new app environment is cloned from: the default base's VC++ layer when it is
/// fresh, else the base asked for. Only the default Windows base is ever swapped.
pub fn install_base(home: &Path, base: &str, engine: &str) -> String {
    pick_base(home, base, engine, layers_enabled())
}

fn pick_base(home: &Path, base: &str, engine: &str, enabled: bool) -> String {
    if base != crate::setup::DEFAULT_WINDOWS_BASE || !enabled {
        return base.to_string();
    }
    let name = layered_name(base, &[VCRUN.id]);
    if fresh(home, base, &name, engine) {
        name
    } else {
        base.to_string()
    }
}

/// One builder per layered base across processes: an flock on `<name>.lock`, which the
/// kernel releases when the builder exits or crashes (the file stays; it is never removed, so
/// two takers cannot each delete the other's lock). Released by an explicit unlock
/// ([`crate::lockfile`]): a child forked meanwhile must not keep the next build out.
pub(crate) struct BuildLock(
    #[allow(dead_code, reason = "held for its flock")] crate::lockfile::LockFile,
);

impl BuildLock {
    fn take(home: &Path, name: &str) -> Result<BuildLock> {
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::OpenOptionsExt;
        let d = layers_dir(home);
        std::fs::create_dir_all(&d).map_err(|e| Error::io_path("create", &d, e))?;
        let p = d.join(format!("{name}.lock"));
        let f = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&p)
            .map_err(|e| Error::io_path("open", &p, e))?;
        // SAFETY: flock on a descriptor this function owns.
        if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err(Error::Busy(format!("the {name} base is being built")));
        }
        Ok(BuildLock(crate::lockfile::LockFile::held(f)))
    }
}

/// Build the layer bases `base` + `layers` (`vmmate setup vcrun`): a fresh environment of
/// `base`, each layer's dependencies installed from the pinned catalogue, saved as the layered
/// base, the environment destroyed. Nothing happens when the layer is already fresh.
pub fn build(
    rt: &crate::runtime::Runtime,
    base: &str,
    layers: &[&str],
    opts: &crate::runtime::RunOptions,
    progress: &(dyn Fn(Value) + Sync),
) -> Result<Value> {
    let home = rt.home().to_path_buf();
    let build = crate::profile::engine_build(rt.engine_install_root());
    let engine = crate::profile::engine_identity(rt.engine_install_root());
    let mut chosen = vec![];
    for id in layers {
        let l = layer(id).ok_or_else(|| {
            Error::InvalidArgument(format!(
                "unknown runtime layer {id:?} (known: {})",
                ORDER.map(|l| l.id).join(", ")
            ))
        })?;
        if l.extra && !extra_runtimes_enabled() {
            return Err(Error::PolicyViolation(format!(
                "the {} layer is off (VMMATE_RUNTIMES_EXTRA=1 turns it on)",
                l.id
            )));
        }
        for d in l.deps {
            if crate::fetch::dependency(d).is_none() {
                return Err(Error::NotFound(format!(
                    "the {} layer needs {d}, which this build cannot install",
                    l.id
                )));
            }
        }
        chosen.push(l);
    }
    let ids: Vec<&str> = chosen.iter().map(|l| l.id).collect();
    let name = layered_name(base, &ids);
    crate::engine::openwine::valid_base_name(&name)?;
    rt.check_person_default_base(base)?;
    rt.check_person_default_base(&name)?;
    if fresh(&home, base, &name, &engine) {
        return Ok(json!({"base": name, "already": true}));
    }
    for l in &chosen {
        for d in l.deps {
            if let Some(c) = vmmate_store::consent::of_dependency(d)
                && !vmmate_store::consent::agreed(&home, c)
            {
                return Err(Error::NeedsConsent(vmmate_store::consent::refusal(c)));
            }
        }
    }
    let stamp = base_stamp(&home, base)
        .ok_or_else(|| Error::NotFound(format!("no Windows base {base:?}")))?;
    let _lock = BuildLock::take(&home, &name)?;
    // another builder may have finished while this one waited for nothing (the lock is
    // non-blocking, but a build that ended just before the take leaves a fresh layer)
    if fresh(&home, base, &name, &engine) {
        return Ok(json!({"base": name, "already": true}));
    }
    // the marker goes first and comes back last: no install clones a half-written layer
    let p = marker_path(&home, &name);
    match std::fs::remove_file(&p) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(Error::io_path("remove", &p, e)),
    }
    let env = rt.env_create(base, None)?["env"]
        .as_str()
        .map(str::to_string)
        .ok_or_else(|| Error::NotFound("env_create returned no env id".into()))?;
    let r = (|| -> Result<Value> {
        let mut installed = vec![];
        for l in &chosen {
            for d in l.deps {
                progress(json!({"step": "installing", "what": d, "layer": l.id}));
                let v = rt.install_dependency(&env, d, false, opts)?;
                installed.push(json!({"dependency": d, "result": v}));
            }
        }
        // a stale layer of the same name is replaced: moved aside first (environments cloned
        // from it are APFS clones and keep their own blocks), then removed
        if let Ok(old) = rt.base_dir(&name) {
            let aside = layers_dir(&home).join(format!("stale-{name}-{}", crate::env::new_id()));
            std::fs::rename(&old, &aside).map_err(|e| Error::io_path("move", &old, e))?;
            let _ = std::fs::remove_dir_all(&aside);
        }
        progress(json!({"step": "saving", "base": name}));
        let snap = rt.base_snapshot(&env, &name)?;
        Ok(json!({"base": name, "installed": installed, "snapshot": snap}))
    })();
    let _ = rt.env_destroy(&env);
    let v = r?;
    let m = Marker {
        from: base.to_string(),
        layers: ids.iter().map(|s| s.to_string()).collect(),
        base_stamp: stamp,
        engine_build: build,
        engine,
    };
    let tmp = p.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec(&m).unwrap_or_default())
        .and_then(|()| std::fs::rename(&tmp, &p))
        .map_err(|e| Error::io_path("write", &p, e))?;
    Ok(v)
}

/// Start `vmmate setup vcrun` detached after first launch (its output in
/// `<home>/logs/setup-vcrun.log`), so `setup windows` does not wait for the download.
/// Returns its pid and log, which `setup windows` reports, so the build it leaves running is
/// visible. `VMMATE_NO_LAYER_BUILD=1` turns it off (tests, offline Macs).
#[allow(
    clippy::disallowed_methods,
    reason = "host-side start of our own `vmmate setup vcrun`, not a guest program; \
              every engine process it starts goes through ConfinedSpawner"
)]
pub fn spawn_background(home: &Path, base: &str) -> Option<(u32, PathBuf)> {
    if !layers_enabled() {
        return None;
    }
    let exe = std::env::current_exe().ok()?;
    let logs = home.join("logs");
    std::fs::create_dir_all(&logs).ok()?;
    let path = logs.join("setup-vcrun.log");
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .ok()?;
    let err = log.try_clone().ok()?;
    let child = std::process::Command::new(exe)
        .args(["setup", "vcrun", "--base", base, "--json"])
        .stdin(std::process::Stdio::null())
        .stdout(log)
        .stderr(err)
        .spawn()
        .ok()?;
    Some((child.id(), path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_stack_in_one_order() {
        assert_eq!(layered_name("b", &["vcrun"]), "b-vcrun");
        assert_eq!(
            layered_name("b", &["dotnet48", "vcrun"]),
            "b-vcrun-dotnet48"
        );
        assert_eq!(layered_name("b", &[]), "b");
        assert!(
            crate::engine::openwine::valid_base_name(&layered_name(
                crate::setup::DEFAULT_WINDOWS_BASE,
                &["vcrun", "dotnet48"]
            ))
            .is_ok()
        );
        // every vcrun dependency is in the catalogue and approved
        for d in VCRUN.deps {
            let dep = crate::fetch::dependency(d).unwrap();
            assert_eq!(dep.pin.status, crate::fetch::PinStatus::Approved, "{d}");
        }
        // .NET has no pin: its layer stays off
        assert!(crate::fetch::dependency("dotnet48").is_none());
    }

    #[test]
    fn install_base_uses_a_fresh_layer_only() {
        let home = std::env::temp_dir().join(format!("vmm-layers-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let base = crate::setup::DEFAULT_WINDOWS_BASE;
        let name = layered_name(base, &["vcrun"]);
        std::fs::create_dir_all(home.join("bases").join(base)).unwrap();
        std::fs::write(home.join("bases").join(base).join("system.reg"), b"x").unwrap();
        assert_eq!(install_base(&home, base, "e@3"), base, "no layer yet");
        std::fs::create_dir_all(home.join("bases").join(&name)).unwrap();
        std::fs::create_dir_all(layers_dir(&home)).unwrap();
        let m = Marker {
            from: base.into(),
            layers: vec!["vcrun".into()],
            base_stamp: base_stamp(&home, base).unwrap(),
            engine_build: 3,
            engine: "e@3".into(),
        };
        std::fs::write(marker_path(&home, &name), serde_json::to_vec(&m).unwrap()).unwrap();
        assert_eq!(install_base(&home, base, "e@3"), name);
        // VMMATE_NO_LAYER_BUILD=1: today's base
        assert_eq!(pick_base(&home, base, "e@3", false), base);
        assert_eq!(
            install_base(&home, base, "e@4"),
            base,
            "another engine build"
        );
        assert_eq!(
            install_base(&home, "other", "e@3"),
            "other",
            "only the default base"
        );
        // the base was refreshed: stale
        std::thread::sleep(std::time::Duration::from_millis(1100));
        std::fs::write(home.join("bases").join(base).join("system.reg"), b"xy").unwrap();
        assert_eq!(install_base(&home, base, "e@3"), base);
        // one build at a time
        let l = BuildLock::take(&home, &name).unwrap();
        assert!(BuildLock::take(&home, &name).is_err());
        drop(l);
        assert!(BuildLock::take(&home, &name).is_ok());
        // the base auto-refresh holds a layer's build lock, and only a layer's
        assert!(hold_if_layer(&home, base).unwrap().is_none());
        let held = hold_if_layer(&home, &name).unwrap();
        assert!(held.is_some());
        assert!(
            BuildLock::take(&home, &name).is_err(),
            "no layer build meanwhile"
        );
        assert!(hold_if_layer(&home, &name).is_err());
        drop(held);
        assert!(BuildLock::take(&home, &name).is_ok());
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn consent_needed_table() {
        use vmmate_store::consent::{Answer, Component};
        let home = std::env::temp_dir().join(format!("vmm-layers-consent-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let base = crate::setup::DEFAULT_WINDOWS_BASE;
        let name = layered_name(base, &[VCRUN.id]);
        std::fs::create_dir_all(home.join("bases").join(base)).unwrap();
        std::fs::write(home.join("bases").join(base).join("system.reg"), b"x").unwrap();

        // Layers disabled: never needed.
        assert!(!consent_needed_with(&home, base, "e@1", false));
        // Enabled, not fresh, no answer: needed.
        assert!(consent_needed_with(&home, base, "e@1", true));

        // Not Now: still needed (not agreed).
        vmmate_store::consent::record(&home, Component::VisualCpp, Answer::NotNow, 1).unwrap();
        assert!(consent_needed_with(&home, base, "e@1", true));

        // Agreed: not needed.
        vmmate_store::consent::record(&home, Component::VisualCpp, Answer::Agreed, 2).unwrap();
        assert!(!consent_needed_with(&home, base, "e@1", true));

        // Fresh layer without consent: not needed.
        std::fs::remove_file(home.join(vmmate_store::consent::FILE)).unwrap();
        std::fs::create_dir_all(home.join("bases").join(&name)).unwrap();
        std::fs::create_dir_all(layers_dir(&home)).unwrap();
        let m = Marker {
            from: base.into(),
            layers: vec!["vcrun".into()],
            base_stamp: base_stamp(&home, base).unwrap(),
            engine_build: 1,
            engine: "e@1".into(),
        };
        std::fs::write(marker_path(&home, &name), serde_json::to_vec(&m).unwrap()).unwrap();
        assert!(!consent_needed_with(&home, base, "e@1", true));
        // Stale engine without consent: needed again.
        assert!(consent_needed_with(&home, base, "e@2", true));

        let _ = std::fs::remove_dir_all(&home);
    }
}

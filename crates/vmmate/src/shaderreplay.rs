//! The pre-launch shader replay, controller side (`VMMATE_SHADER_REPLAY=1` in the controller's
//! environment, default off; docs/designs/shader-replay.md).
//!
//! - **Record.** With the switch on, an app launch gets `VMMATE_SHADER_REPLAY=1`: its executor
//!   writes manifest version 3 (first-use ordinals) and appends every shader an entry names to
//!   `<pid>-<n>.vpb` in the environment's manifest directory.
//! - **Collect (stop).** After `shadercache::collect_pipelines` merged the manifests, the
//!   per-process packs are parsed (bounded, hash-checked, torn tails dropped) and the store's pack
//!   `<scope>/<app>/shaders.vpb` is rewritten with the shaders the merged manifest names, in first-use
//!   order. Only for an environment's own scope: a shared store never gets bytecode, so it never
//!   crosses environments. The entries the run built are added to the covered set
//!   `<scope>/<app>/<engine>/<gpu>.covered-<os build>.vpm` (they are in Metal's cache now).
//! - **Trigger.** Misses = entries a replay can build that are not covered. A new engine, GPU or OS
//!   build has no covered file yet, so every entry misses (`engine`, `os`); else `misses`.
//! - **Replay.** While the environment has no run or warm session, the Mac is on AC power and no
//!   other replay runs: a maintenance `run_to_completion` of `rundll32 vmmate_d3d.dll,
//!   VmmateShaderReplay` in the environment (same loader, sandbox and executor attach as the app,
//!   so the same Metal cache identity), with the store's manifest as `seed.vpm` and its pack as
//!   `replay.vpb`, `VMMATE_SHADER_REPLAY_RUN=1` and `VMMATE_METAL_MAX_COMPILE=1`. Its executor
//!   writes `replay.out` (the `replay:` line). A finished replay covers what it could build; the
//!   environment is then stopped, which promotes its Metal cache into the store under the title's
//!   key, unless a launch asked it to stop first.
//! - **Stop.** Every launch and run (other than a replay) first writes `replay.stop` into each
//!   running replay's manifest directory and waits up to [`STOP_WAIT`] for them to end.
//! - **When.** The controller's replay thread (`ctl.rs`) sweeps [`FIRST_SWEEP`] after it starts
//!   (an engine update restarts the controller) and every [`SWEEP_EVERY`] after that, one replay at
//!   a time.

use super::*;
use vmmate_gpucmd::manifest::Manifest;
use vmmate_gpucmd::shaderpack::{self, Pack, ReplayLine};

/// The switch, in the controller's environment and on an app's command line.
pub(crate) const SWITCH: &str = "VMMATE_SHADER_REPLAY";
pub(crate) const FIRST_SWEEP: Duration = Duration::from_secs(120);
pub(crate) const SWEEP_EVERY: Duration = Duration::from_secs(60);
/// How long a launch waits for running replays to stop.
pub(crate) const STOP_WAIT: Duration = Duration::from_secs(5);
/// How long a launch waits for a replay that is staging (seeding the environment's Metal cache and
/// manifest directory) to finish: file copies only, so it ends well before this.
pub(crate) const STAGE_WAIT: Duration = Duration::from_secs(60);
/// The replay run's limit. Nested over the other two so the run ends on its own: the executor
/// stops its replay at 30 minutes (vmmate-gpu `replay::MAX_REPLAY`) and the
/// `VmmateShaderReplay` helper polls for at most 31 (vmmate-d3d `REPLAY_WAIT`). Change one only
/// with the others.
const RUN_TIMEOUT_MS: u64 = 33 * 60 * 1000;
const REPLAY_EXE: &str = r"C:\windows\system32\rundll32.exe";
const REPLAY_ENTRY: &str = "vmmate_d3d.dll,VmmateShaderReplay";

/// `VMMATE_SHADER_REPLAY`: "1" on; anything else (unset, "0") off.
pub(crate) fn switch_on(v: Option<&std::ffi::OsStr>) -> bool {
    v.is_some_and(|v| v == "1")
}

/// The controller's switch (`vmmate_brand::var_os`, as the executor reads it).
pub(crate) fn on() -> bool {
    switch_on(vmmate_brand::var_os(SWITCH).as_deref())
}

/// A launch or run in flight ([`Runtime::stop_shader_replays`]): no replay starts until it drops.
pub(crate) struct LaunchGuard<'a> {
    rt: &'a Runtime,
    /// Environments whose replay was still running when the launch went ahead.
    busy: Vec<String>,
}

impl LaunchGuard<'_> {
    /// Whether environment `id`'s replay was still running when the launch went ahead: its
    /// compiles may still be writing the environment's Metal cache, so the launch must not seed it.
    pub(crate) fn replay_running(&self, id: &str) -> bool {
        self.busy.iter().any(|b| b == id)
    }
}

impl Drop for LaunchGuard<'_> {
    fn drop(&mut self) {
        self.rt
            .launching
            .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

/// A registered replay: its manifest directory once it runs (None while it stages), whether a
/// launch asked it to stop, and whether its run ended and the controller is stopping its
/// environment (only a launch of that environment waits for that).
pub(super) struct ReplayRec {
    pipes: Option<PathBuf>,
    requested: bool,
    stopping: bool,
}

/// The OS build (`kern.osversion`), as a file-name part ([A-Za-z0-9], at most 16).
fn os_build() -> String {
    let mut buf = [0u8; 64];
    let mut len = buf.len();
    // SAFETY: a NUL-terminated name and a buffer of `len` bytes; sysctl writes at most `len`.
    let r = unsafe {
        libc::sysctlbyname(
            c"kern.osversion".as_ptr(),
            buf.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if r != 0 {
        return "unknown".into();
    }
    os_part(&buf[..len.min(buf.len())])
}

/// [`os_build`]'s sanitising: alphanumerics only, at most 16, "unknown" when none.
pub(crate) fn os_part(raw: &[u8]) -> String {
    let s: String = raw
        .iter()
        .take_while(|&&b| b != 0)
        .filter(|b| b.is_ascii_alphanumeric())
        .take(16)
        .map(|&b| char::from(b))
        .collect();
    if s.is_empty() { "unknown".into() } else { s }
}

/// Whether IOKit's providing power source type is AC power (`kIOPSACPowerValue`; a Mac without a
/// battery reports it too).
pub(crate) fn on_ac(kind: &str) -> bool {
    kind == "AC Power"
}

/// The power source the Mac draws from (IOKit power sources; None: unknown, treated as battery).
fn power_source() -> Option<String> {
    use std::ffi::c_void;
    #[link(name = "IOKit", kind = "framework")]
    unsafe extern "C" {
        fn IOPSCopyPowerSourcesInfo() -> *const c_void;
        fn IOPSGetProvidingPowerSourceType(blob: *const c_void) -> *const c_void;
    }
    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFRelease(cf: *const c_void);
        fn CFStringGetCString(
            s: *const c_void,
            buf: *mut std::ffi::c_char,
            len: isize,
            encoding: u32,
        ) -> bool;
    }
    const UTF8: u32 = 0x0800_0100;
    // SAFETY: the blob is owned (Copy rule) and released once; the type string follows the Get
    // rule (owned by the blob, read before the release); the buffer's length is passed.
    unsafe {
        let blob = IOPSCopyPowerSourcesInfo();
        if blob.is_null() {
            return None;
        }
        let kind = IOPSGetProvidingPowerSourceType(blob);
        let mut buf = [0u8; 64];
        let ok = !kind.is_null()
            && CFStringGetCString(kind, buf.as_mut_ptr().cast(), buf.len() as isize, UTF8);
        CFRelease(blob);
        if !ok {
            return None;
        }
        let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
        Some(String::from_utf8_lossy(&buf[..end]).into_owned())
    }
}

fn ac_power() -> bool {
    power_source().is_some_and(|k| on_ac(&k))
}

/// The covered set's file for `key` and OS build `os`: beside the store entry, so a promotion
/// (which swaps the entry directory) keeps it.
pub(crate) fn covered_path(key: &crate::shadercache::Key, home: &Path, os: &str) -> PathBuf {
    let entry = key.dir(home);
    let gpu = entry
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    entry.with_file_name(format!("{gpu}.covered-{os}.vpm"))
}

/// The store's pack beside the app's manifest.
fn store_pack_path(key: &crate::shadercache::Key, home: &Path) -> PathBuf {
    key.manifest_path(home)
        .with_file_name(shaderpack::STORE_FILE)
}

/// A file of the store, at most `cap` bytes (None: absent, larger, not a regular file).
fn read_capped(path: &Path, cap: usize) -> Option<Vec<u8>> {
    use std::io::Read;
    let f = std::fs::File::open(path).ok()?;
    let m = f.metadata().ok()?;
    if !m.is_file() || m.len() > cap as u64 {
        return None;
    }
    let mut b = Vec::with_capacity(m.len() as usize);
    f.take(cap as u64 + 1).read_to_end(&mut b).ok()?;
    Some(b)
}

fn read_manifest(path: &Path) -> Manifest {
    read_capped(path, vmmate_gpucmd::manifest::MAX_BYTES)
        .and_then(|b| Manifest::parse(&b).ok())
        .unwrap_or_default()
}

fn read_pack(path: &Path) -> Pack {
    read_capped(path, shaderpack::MAX_BYTES)
        .and_then(|b| shaderpack::parse(&b, false).ok())
        .map(|(p, _)| p)
        .unwrap_or_default()
}

/// Writes a store file through a temporary file renamed over it.
fn write_store(path: &Path, bytes: &[u8]) -> std::result::Result<(), String> {
    let parent = path.parent().ok_or("store file without a parent")?;
    std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
    std::fs::write(&tmp, bytes).map_err(|e| format!("{}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("{}: {e}", path.display())
    })
}

/// A per-process pack's name: `<pid>-<n>.vpb`.
fn is_process_pack(n: &str) -> bool {
    n.strip_suffix(".vpb")
        .and_then(|b| b.split_once('-'))
        .is_some_and(|(a, b)| {
            !a.is_empty()
                && !b.is_empty()
                && a.len() <= 10
                && b.len() <= 20
                && a.bytes().chain(b.bytes()).all(|c| c.is_ascii_digit())
        })
}

/// Stop: the environment's per-process packs (read relative to the manifest directory opened
/// without following links, each bounded and parsed, then removed) merged into the store's pack
/// for the merged manifest; and `recorded` added to the covered set. Returns what it did.
pub(crate) fn collect(
    home: &Path,
    key: &crate::shadercache::Key,
    env: &Path,
    recorded: &Manifest,
) -> Value {
    use crate::shadercache as sc;
    let Ok(Some(dir)) = sc::open_pipelines_dir(env, false) else {
        return json!(null);
    };
    let shown = crate::policy::real_path(env).join(sc::PIPELINES_DIR);
    let names: Vec<String> = sc::names_at(&dir, &shown)
        .unwrap_or_default()
        .into_iter()
        .filter(|n| is_process_pack(n))
        .take(64)
        .collect();
    let (mut packs, mut refused, mut torn) = (Vec::new(), 0usize, 0usize);
    // what is read stays bounded however many processes recorded: the store keeps at most
    // MAX_BYTES, so twice that is read at most (the first packs win; the rest wait for the next run)
    let mut budget = 2 * shaderpack::MAX_BYTES as u64;
    for n in &names {
        let parsed = sc::openat(&dir, n, libc::O_RDONLY | libc::O_NONBLOCK)
            .ok()
            .and_then(|mut f| {
                use std::io::Read;
                let m = f.metadata().ok()?;
                if !m.is_file() || m.len() > shaderpack::MAX_BYTES as u64 || m.len() > budget {
                    return None;
                }
                budget -= m.len();
                let mut b = Vec::with_capacity(m.len() as usize);
                (&mut f)
                    .take(shaderpack::MAX_BYTES as u64 + 1)
                    .read_to_end(&mut b)
                    .ok()?;
                shaderpack::parse(&b, true).ok()
            });
        match parsed {
            Some((p, t)) => {
                torn += usize::from(t);
                packs.push(p);
            }
            None => refused += 1,
        }
    }
    for n in &names {
        sc::unlinkat(&dir, n);
    }
    // bytecode only in an environment's own scope (never a shared store)
    if !matches!(key.scope, sc::Scope::Env(_)) {
        return json!({"packs": names.len(), "kept": false});
    }
    let manifest = read_manifest(&key.manifest_path(home));
    let store = store_pack_path(key, home);
    let old = read_pack(&store);
    let merged = Pack::ordered_for(&manifest, packs.iter().chain(std::iter::once(&old)));
    let mut out = json!({"packs": names.len(), "refused": refused, "torn": torn, "shaders": merged.shaders.len(), "bytes": merged.bytes});
    if !packs.is_empty()
        && let Err(e) = write_store(&store, &merged.encode())
    {
        out["error"] = json!(e);
    }
    if !recorded.is_empty() {
        let path = covered_path(key, home, &os_build());
        let mut covered = read_manifest(&path);
        covered.merge(recorded);
        let _ = write_store(&path, &covered.encode());
    }
    out
}

/// Why `key`'s environment needs a replay and how many entries miss (None: nothing misses).
pub(crate) fn need(
    home: &Path,
    key: &crate::shadercache::Key,
    os: &str,
) -> Option<(&'static str, usize)> {
    let manifest = read_manifest(&key.manifest_path(home));
    let pack = read_pack(&store_pack_path(key, home));
    let path = covered_path(key, home, os);
    let covered = read_manifest(&path);
    let n = shaderpack::misses(&manifest, &pack, &covered);
    if n == 0 {
        return None;
    }
    let reason = if path.is_file() {
        "misses"
    } else {
        let gpu_dir = key.dir(home);
        let other_os = path
            .parent()
            .and_then(|d| std::fs::read_dir(d).ok())
            .is_some_and(|rd| {
                let prefix = format!(
                    "{}.covered-",
                    gpu_dir
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default()
                );
                rd.flatten()
                    .any(|e| e.file_name().to_string_lossy().starts_with(&prefix))
            });
        let engine_dir = gpu_dir.parent();
        let other_engine = engine_dir
            .and_then(Path::parent)
            .and_then(|app| std::fs::read_dir(app).ok())
            .is_some_and(|rd| {
                rd.flatten().any(|e| {
                    e.file_type().is_ok_and(|t| t.is_dir())
                        && Some(e.path().as_path()) != engine_dir
                })
            });
        if other_os {
            "os"
        } else if other_engine {
            "engine"
        } else {
            "new"
        }
    };
    Some((reason, n))
}

impl Runtime {
    /// Every launch and run other than a replay: replays are asked to stop and waited for. A
    /// staging replay (still seeding the environment's directories) backs out when its staging
    /// ends, and the launch waits for that, at most [`STAGE_WAIT`], so the two never seed the same
    /// directories at once. A running replay gets `replay.stop` (written relative to the manifest
    /// directory without following links) and is waited for at most [`STOP_WAIT`]; one still
    /// running after that is named in the guard ([`LaunchGuard::replay_running`]) and logged. The
    /// guard marks the launch as in flight until it is dropped (at the launch's end), so no replay
    /// registers meanwhile ([`Runtime::replay_begin`] checks it under the same lock). A replay
    /// whose run ended and whose environment the controller is stopping (outside the lock) is
    /// waited for, at most [`STAGE_WAIT`], only by a launch of that environment (`env`; None:
    /// every environment, the controller's shutdown).
    pub(crate) fn stop_shader_replays(&self, env: Option<&str>) -> LaunchGuard<'_> {
        {
            let mut r = lk(&self.replays);
            self.launching
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if r.is_empty() {
                return LaunchGuard {
                    rt: self,
                    busy: Vec::new(),
                };
            }
            for (id, rec) in r.iter_mut() {
                if rec.stopping {
                    continue;
                }
                rec.requested = true;
                let Some(env) = rec.pipes.as_deref().and_then(Path::parent) else {
                    continue;
                };
                match crate::shadercache::open_pipelines_dir(env, false) {
                    Ok(Some(d)) => {
                        let _ = crate::shadercache::write_at(&d, shaderpack::STOP_FILE, b"stop\n");
                    }
                    _ => {
                        eprintln!("vmmate: shader replay in {id}: no manifest directory to stop it")
                    }
                }
            }
        }
        let t0 = Instant::now();
        let busy = loop {
            {
                let r = lk(&self.replays);
                let ours = |id: &String, rec: &ReplayRec| {
                    !rec.stopping || env.is_none_or(|e| e == id.as_str())
                };
                let mut long = false;
                let mut left = Vec::new();
                for (id, rec) in r.iter().filter(|(id, rec)| ours(id, rec)) {
                    long |= rec.pipes.is_none() || rec.stopping;
                    left.push(id.clone());
                }
                if left.is_empty()
                    || (!long && t0.elapsed() >= STOP_WAIT)
                    || t0.elapsed() >= STAGE_WAIT
                {
                    break left;
                }
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        for id in &busy {
            eprintln!(
                "vmmate: shader replay in {id} still running after {} ms; the launch goes ahead \
                 (a launch of that environment skips its shader-cache seed)",
                t0.elapsed().as_millis()
            );
        }
        LaunchGuard { rt: self, busy }
    }

    /// Registers environment `id`'s replay as staging, under the registry's lock: false (nothing
    /// registered) while a launch or another replay is in flight.
    fn replay_begin(&self, id: &str) -> bool {
        let mut r = lk(&self.replays);
        if !r.is_empty() || self.launching.load(std::sync::atomic::Ordering::SeqCst) > 0 {
            return false;
        }
        r.insert(
            id.to_string(),
            ReplayRec {
                pipes: None,
                requested: false,
                stopping: false,
            },
        );
        true
    }

    /// Staging ended: the replay runs with manifest directory `pipes` (true), or a launch asked
    /// it to stop meanwhile (false: still registered, so that launch keeps waiting until the caller
    /// cleaned up and called [`Runtime::replay_end`]).
    fn replay_staged(&self, id: &str, pipes: &Path) -> bool {
        let mut r = lk(&self.replays);
        match r.get_mut(id) {
            Some(rec) if !rec.requested => {
                rec.pipes = Some(pipes.to_path_buf());
                true
            }
            _ => false,
        }
    }

    /// Unregisters environment `id`'s replay: whether a launch asked it to stop.
    fn replay_end(&self, id: &str) -> bool {
        lk(&self.replays)
            .remove(id)
            .is_some_and(|rec| rec.requested)
    }

    /// The replay's run ended. Decided under the registry's lock: a launch asked it to stop
    /// (false: unregistered, the environment is that launch's now), or the caller stops the
    /// environment (true: marked stopping, so only a launch of this environment waits; the caller
    /// stops it outside the lock and then calls [`Runtime::replay_end`]).
    fn replay_finish(&self, id: &str) -> bool {
        let mut r = lk(&self.replays);
        match r.get_mut(id) {
            Some(rec) if !rec.requested => {
                rec.stopping = true;
                true
            }
            _ => {
                r.remove(id);
                false
            }
        }
    }

    /// Stop of an environment whose app recorded (`shader_cache_promote`): collects its shader
    /// packs and coverage (see the module docs). Null with the switch off.
    pub(crate) fn shader_replay_collect(
        &self,
        key: &crate::shadercache::Key,
        dir: &Path,
        recorded: &Manifest,
    ) -> Value {
        if !on() {
            return json!(null);
        }
        collect(&self.home, key, dir, recorded)
    }

    /// The app of environment `id` with the newest store pack (a replay serves one app).
    fn replay_app(&self, id: &str) -> Option<String> {
        let scope = crate::shadercache::Scope::Env(id.to_string()).dir(&self.home);
        let mut best: Option<(std::time::SystemTime, String)> = None;
        for e in std::fs::read_dir(scope).ok()?.flatten().take(512) {
            let Some(app) = e.file_name().to_str().map(str::to_string) else {
                continue;
            };
            let pack = e.path().join(shaderpack::STORE_FILE);
            if let Ok(t) = std::fs::symlink_metadata(&pack).and_then(|m| {
                if m.is_file() {
                    m.modified()
                } else {
                    Err(std::io::ErrorKind::Other.into())
                }
            }) && best.as_ref().is_none_or(|(b, _)| t > *b)
            {
                best = Some((t, app));
            }
        }
        best.map(|(_, a)| a)
    }

    /// Replays environment `id`'s shaders now if they need it and the conditions hold (see the
    /// module docs): `{"skipped": why}`, or what the replay did.
    pub fn shader_replay(&self, id: &str) -> Result<Value> {
        if !on() {
            return Ok(json!({"skipped": "VMMATE_SHADER_REPLAY is off"}));
        }
        if self
            .shared_shader_store
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            return Ok(json!({"skipped": "shared shader store"}));
        }
        let meta = self.meta(id)?;
        if lk(&self.live).contains_key(id) || lk(&self.warm).has(id) {
            return Ok(json!({"skipped": "the environment is running"}));
        }
        if !lk(&self.replays).is_empty()
            || self.launching.load(std::sync::atomic::Ordering::SeqCst) > 0
        {
            return Ok(json!({"skipped": "a launch or another replay is in flight"}));
        }
        if !ac_power() {
            return Ok(json!({"skipped": "on battery"}));
        }
        let Some(app) = self.replay_app(id) else {
            return Ok(json!({"skipped": "no shader pack"}));
        };
        let key = crate::shadercache::Key {
            app: app.clone(),
            engine: self.engine_identity(),
            gpu: crate::shadercache::gpu_key(),
            scope: crate::shadercache::Scope::Env(id.to_string()),
        };
        let os = os_build();
        let Some((reason, misses)) = need(&self.home, &key, &os) else {
            return Ok(json!({"skipped": "nothing misses"}));
        };
        if !meta
            .dir
            .join("drive_c/windows/system32/vmmate_d3d.dll")
            .is_file()
        {
            return Ok(json!({"skipped": "no vmmate_d3d.dll in the environment"}));
        }
        // Registered (staging) before anything in the environment is touched, under the lock
        // stop_shader_replays counts launches under: a launch that starts while this stages waits
        // for it to back out, so the two never seed the same directories at once.
        if !self.replay_begin(id) {
            return Ok(json!({"skipped": "a launch or another replay is in flight"}));
        }
        // the title's key: the environment's Metal cache seeds from the store and is promoted
        // under it after the run (the replay run itself never taints)
        let (cache, pipes) = self.shader_cache_launch_for(id, &meta.dir, app.clone());
        let Some(pipes) = pipes else {
            self.replay_end(id);
            return Ok(json!({"skipped": "no manifest directory", "shader_cache": cache}));
        };
        let manifest = read_manifest(&key.manifest_path(&self.home));
        let pack = read_pack(&store_pack_path(&key, &self.home));
        let staged = crate::shadercache::seed_pipelines(&key.manifest_path(&self.home), &meta.dir)
            .and_then(|_| {
                let d = crate::shadercache::open_pipelines_dir(&meta.dir, false)?
                    .ok_or("no manifest directory")?;
                crate::shadercache::write_at(&d, shaderpack::REPLAY_FILE, &pack.encode())
            });
        if let Err(e) = staged {
            self.replay_end(id);
            return Ok(json!({"skipped": "staging failed", "error": e}));
        }
        if !self.replay_staged(id, &pipes) {
            // a launch started while this staged: its pack goes, then the launch goes ahead
            if let Ok(Some(d)) = crate::shadercache::open_pipelines_dir(&meta.dir, false) {
                crate::shadercache::unlinkat(&d, shaderpack::REPLAY_FILE);
            }
            self.replay_end(id);
            return Ok(json!({"skipped": "a launch started while the replay staged"}));
        }
        let opts = RunOptions {
            refuse_join: true,
            shader_replay: Some(pipes.clone()),
            ..RunOptions::default()
        };
        let ran = self.run_to_completion(
            id,
            REPLAY_EXE,
            &[REPLAY_ENTRY.to_string()],
            RUN_TIMEOUT_MS,
            &opts,
            None,
        );
        let line = crate::shadercache::open_pipelines_dir(&meta.dir, false)
            .ok()
            .flatten()
            .and_then(|d| {
                use std::io::Read;
                let mut s = String::new();
                crate::shadercache::openat(
                    &d,
                    shaderpack::OUT_FILE,
                    libc::O_RDONLY | libc::O_NONBLOCK,
                )
                .ok()?
                .take(4096)
                .read_to_string(&mut s)
                .ok()?;
                ReplayLine::parse(s.lines().next()?)
            });
        if line.is_some_and(|l| !l.stopped) {
            let path = covered_path(&key, &self.home, &os);
            let mut covered = read_manifest(&path);
            covered.merge(&shaderpack::replayable(&manifest, &pack));
            let _ = write_store(&path, &covered.encode());
        }
        // A launch that asked this replay to stop is never stopped by it; otherwise the
        // environment stops here (promoting its Metal cache), outside the registry's lock so no
        // launch of another environment waits for it.
        let stopped = self.replay_finish(id).then(|| {
            let s = self.stop(id).map_err(|e| e.to_string());
            self.replay_end(id);
            s
        });
        Ok(json!({
            "env": id,
            "app": app,
            "reason": reason,
            "misses": misses,
            "line": line.map(|l| l.line()),
            "run": match ran { Ok(v) => json!({"exit_code": v["exit_code"]}), Err(e) => json!({"error": e.to_string()}) },
            "stopped_after": stopped.map(|s| match s { Ok(v) => v["shader_cache"].clone(), Err(e) => json!({"error": e}) }),
            "shader_cache": cache,
        }))
    }

    /// One sweep: the first environment whose replay ran (one per sweep; the rest wait for the
    /// next). Environments with a running app are skipped by `shader_replay` itself.
    pub fn shader_replay_sweep(&self) -> Value {
        if !on() {
            return json!(null);
        }
        let store = self.home.join(crate::shadercache::STORE_DIR).join("env");
        let ids: Vec<String> = std::fs::read_dir(&store)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| e.file_name().to_str().map(str::to_string))
            .take(512)
            .collect();
        for id in ids {
            if self.meta(&id).is_err() {
                continue;
            }
            match self.shader_replay(&id) {
                Ok(v) if v.get("skipped").is_none() => {
                    eprintln!("vmmate: shader replay: {v}");
                    return v;
                }
                Ok(_) => {}
                Err(e) => eprintln!("vmmate: shader replay in {id}: {e}"),
            }
        }
        json!(null)
    }

    /// The controller's replay thread (`ctl.rs`): sweeps after [`FIRST_SWEEP`], then every
    /// [`SWEEP_EVERY`], until `stop` says the controller is ending (running replays are then
    /// asked to stop). Returns at once with the switch off.
    pub fn shader_replay_loop(&self, stop: &dyn Fn() -> bool) {
        if !on() {
            return;
        }
        let mut next = Instant::now() + FIRST_SWEEP;
        while !stop() {
            if Instant::now() >= next {
                self.shader_replay_sweep();
                next = Instant::now() + SWEEP_EVERY;
            }
            std::thread::sleep(Duration::from_secs(1));
        }
        drop(self.stop_shader_replays(None));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_switch_is_exactly_one() {
        assert!(switch_on(Some(std::ffi::OsStr::new("1"))));
        for v in ["0", "", "true", "yes", " 1"] {
            assert!(!switch_on(Some(std::ffi::OsStr::new(v))), "{v:?}");
        }
        assert!(!switch_on(None));
    }

    #[test]
    fn only_ac_power_counts() {
        assert!(on_ac("AC Power"));
        for k in ["Battery Power", "UPS Power", "", "AC Power "] {
            assert!(!on_ac(k), "{k:?}");
        }
    }

    #[test]
    fn os_builds_become_safe_file_name_parts() {
        assert_eq!(os_part(b"27C61\0\0"), "27C61");
        assert_eq!(os_part(b"../27C/61"), "27C61");
        assert_eq!(os_part(b"\0"), "unknown");
        assert_eq!(os_part(&[b'A'; 40]).len(), 16);
    }

    /// 880 P1: a launch that starts while a replay stages waits until the replay backed out, and
    /// no replay registers while a launch is in flight.
    #[test]
    fn a_launch_waits_for_a_staging_replay_and_the_replay_backs_out() {
        let (rt, id, dir, _root) = crate::runtime::tests::test_runtime("replay-stage-race");
        let pipes = dir.join(crate::shadercache::PIPELINES_DIR);
        assert!(rt.replay_begin(&id));
        std::thread::scope(|s| {
            let replay = s.spawn(|| {
                std::thread::sleep(Duration::from_millis(300)); // seeding
                let runs = rt.replay_staged(&id, &pipes);
                let cleaned = Instant::now();
                if !runs {
                    rt.replay_end(&id);
                }
                (runs, cleaned)
            });
            std::thread::sleep(Duration::from_millis(50));
            let guard = rt.stop_shader_replays(Some(&id));
            let launched = Instant::now();
            let (runs, cleaned) = replay.join().expect("no panic");
            assert!(
                !runs,
                "the replay ran although a launch started while it staged"
            );
            assert!(launched >= cleaned, "the launch went ahead during staging");
            assert!(!guard.replay_running(&id));
            assert!(lk(&rt.replays).is_empty());
            assert!(!rt.replay_begin(&id), "a replay registered during a launch");
            drop(guard);
        });
        assert!(
            rt.replay_begin(&id),
            "the launch's end lets replays register again"
        );
        assert!(rt.replay_staged(&id, &pipes));
        assert!(!rt.replay_end(&id));
    }

    /// 880 P2: a replay that does not stop within STOP_WAIT is named in the launch's guard (the
    /// launch of that environment skips its seed), and it was asked to stop.
    #[test]
    fn a_replay_still_running_after_the_stop_wait_is_named_in_the_guard() {
        let (rt, id, dir, _root) = crate::runtime::tests::test_runtime("replay-stop-wait");
        let pipes = dir.join(crate::shadercache::PIPELINES_DIR);
        std::fs::create_dir_all(&pipes).unwrap();
        assert!(rt.replay_begin(&id));
        assert!(rt.replay_staged(&id, &pipes));
        let t0 = Instant::now();
        let guard = rt.stop_shader_replays(Some(&id));
        assert!(t0.elapsed() >= STOP_WAIT && t0.elapsed() < STAGE_WAIT);
        assert!(guard.replay_running(&id));
        assert!(!guard.replay_running("another"));
        assert!(pipes.join(shaderpack::STOP_FILE).is_file());
        drop(guard);
        assert!(rt.replay_end(&id), "the launch asked the replay to stop");
        let guard = rt.stop_shader_replays(Some(&id));
        assert!(!guard.replay_running(&id));
    }

    /// 880 P5: the controller stops a finished replay's environment outside the registry's lock:
    /// a launch of another environment does not wait for that stop, a launch of the same one does
    /// (and does not ask the finished replay to stop).
    #[test]
    fn only_a_launch_of_the_same_environment_waits_for_a_finished_replays_stop() {
        let (rt, id, dir, _root) = crate::runtime::tests::test_runtime("replay-finish");
        let pipes = dir.join(crate::shadercache::PIPELINES_DIR);
        std::fs::create_dir_all(&pipes).unwrap();
        assert!(rt.replay_begin(&id));
        assert!(rt.replay_staged(&id, &pipes));
        assert!(
            rt.replay_finish(&id),
            "nothing asked it to stop: the caller stops the environment"
        );
        // Ordering only, no wall-clock limit: the environment's stop does not end until the other
        // environment's launch has returned (a launch that waited for it would time out and name
        // it as still running), and the same environment's launch returns only after it ended.
        let (go, wait) = std::sync::mpsc::channel::<()>();
        std::thread::scope(|s| {
            let (rtr, idr) = (&rt, id.as_str());
            let stop = s.spawn(move || {
                wait.recv().expect("the test sends go");
                std::thread::sleep(Duration::from_millis(200)); // the environment's stop
                let ended = Instant::now();
                assert!(
                    !rtr.replay_end(idr),
                    "the finished replay was asked to stop"
                );
                ended
            });
            let other = rt.stop_shader_replays(Some("another"));
            let other_done = Instant::now();
            assert!(
                !other.replay_running("another") && !other.replay_running(&id),
                "the other environment's launch waited for this environment's stop"
            );
            drop(other);
            go.send(()).expect("the stop thread waits");
            let same = rt.stop_shader_replays(Some(&id));
            let launched = Instant::now();
            let ended = stop.join().expect("no panic");
            assert!(
                other_done < ended,
                "the other launch finished after the stop"
            );
            assert!(
                launched >= ended,
                "the launch went ahead during its environment's stop"
            );
            assert!(!same.replay_running(&id));
            drop(same);
        });
        assert!(!pipes.join(shaderpack::STOP_FILE).exists());
        assert!(lk(&rt.replays).is_empty());
    }

    #[test]
    fn process_pack_names() {
        assert!(is_process_pack("123-0.vpb"));
        assert!(!is_process_pack("123-0.vpm"));
        assert!(!is_process_pack("replay.vpb"));
        assert!(!is_process_pack("shaders.vpb"));
        assert!(!is_process_pack("1-x.vpb"));
        assert!(!is_process_pack("../1-2.vpb"));
    }

    fn key(scope: crate::shadercache::Scope) -> crate::shadercache::Key {
        crate::shadercache::Key {
            app: "a".repeat(32),
            engine: "e".repeat(32),
            gpu: "g".repeat(16),
            scope,
        }
    }

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("vmmate-replay-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn pipeline(vs: &[u8], ps: &[u8]) -> vmmate_gpucmd::manifest::Pipeline {
        use vmmate_gpucmd::manifest::{Blend, COLOR_SLOTS, Pipeline, ShaderRef, VERTEX_SLOTS};
        Pipeline {
            vs: ShaderRef::of(vs),
            ps: Some(ShaderRef::of(ps)),
            gs: None,
            hs: None,
            ds: None,
            layout: None,
            strides: [0; VERTEX_SLOTS],
            colors: [0; COLOR_SLOTS],
            depth: 0,
            blend: [Blend::default(); COLOR_SLOTS],
            alpha_to_coverage: false,
            points: false,
            zbias: false,
            samples: 1,
            sample_mask: u32::MAX,
            layer_class: 0,
            gs_topology: 0,
        }
    }

    /// A stop collects the packs into an environment's own store, never a shared one; the
    /// covered set grows by what the run recorded, and the trigger counts what is left.
    #[test]
    fn packs_are_kept_only_in_an_environments_scope_and_misses_follow_coverage() {
        use vmmate_gpucmd::cmd::ShaderStage;
        let root = tmp("collect");
        let (home, env) = (root.join("home"), root.join("env"));
        std::fs::create_dir_all(env.join(crate::shadercache::PIPELINES_DIR)).unwrap();
        let (v1, p1, v2, p2) = (vec![1u8; 20], vec![2u8; 20], vec![3u8; 20], vec![4u8; 20]);
        let (a, b) = (pipeline(&v1, &p1), pipeline(&v2, &p2));
        let mut m = Manifest::default();
        m.pipelines.insert(a.clone());
        m.pipelines.insert(b.clone());
        let mut raw = shaderpack::header().to_vec();
        for (s, by) in [
            (ShaderStage::Vertex, &v1),
            (ShaderStage::Pixel, &p1),
            (ShaderStage::Vertex, &v2),
            (ShaderStage::Pixel, &p2),
        ] {
            shaderpack::push_record(&mut raw, s, by);
        }
        raw.extend_from_slice(&[0, 9]); // a torn tail
        let pdir = env.join(crate::shadercache::PIPELINES_DIR);
        let put = || std::fs::write(pdir.join("100-0.vpb"), &raw).unwrap();
        // shared scope: read and removed, nothing kept
        let shared = key(crate::shadercache::Scope::Shared);
        write_store(&shared.manifest_path(&home), &m.encode()).unwrap();
        put();
        let v = collect(&home, &shared, &env, &Manifest::default());
        assert_eq!(v["kept"], json!(false));
        assert!(!pdir.join("100-0.vpb").exists());
        assert!(!store_pack_path(&shared, &home).exists());
        // the environment's own scope: kept, ordered, the torn tail dropped
        let own = key(crate::shadercache::Scope::Env("0123456789abcdef".into()));
        write_store(&own.manifest_path(&home), &m.encode()).unwrap();
        put();
        let mut recorded = Manifest::default();
        recorded.pipelines.insert(a.clone());
        let v = collect(&home, &own, &env, &recorded);
        assert_eq!(v["shaders"], json!(4), "{v}");
        assert_eq!(v["torn"], json!(1), "{v}");
        let os = os_build();
        // a was recorded (covered): b still misses
        assert_eq!(need(&home, &own, &os), Some(("misses", 1)));
        // another OS build: nothing covered there, every entry misses
        assert_eq!(need(&home, &own, "0ther"), Some(("os", 2)));
        // another engine: likewise
        let mut other = own.clone();
        other.engine = "f".repeat(32);
        std::fs::create_dir_all(own.dir(&home)).unwrap();
        assert_eq!(need(&home, &other, &os), Some(("engine", 2)));
        let _ = std::fs::remove_dir_all(&root);
    }
}

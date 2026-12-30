//! Per-title profiles in the controller (docs/designs/no-bottles.md §3.1 item 4): the appliers
//! that turn a [`vmmate_compatdb::Resolved`] into a launch's options, its `WINEDLLOVERRIDES`
//! entries and its arguments, plus the local record (the person's override) and the MCP tools
//! `profile_explain` / `profile_set`.
//!
//! Precedence (§3.1): explicit call arguments > the person's override > learned records > the
//! title profile > the engine-family profile > the controller's defaults. The applier fills only
//! the call keys the caller did not give, so an agent keeps every knob.
//!
//! A profile reaches nothing but the closed set below: renderer enums, the D3D face, argument
//! tokens, allowlisted DLL load orders, runtime ids of `fetch.rs`'s catalogue and compiled-in
//! switches. Never network/egress, grants, Mac files, serial, sandbox policy, trace channels,
//! environment variables or the Steam login designation (a unit test checks the output set).

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use vmmate_compatdb::facts::{ExeFacts, FsProbe, NoDir};
use vmmate_compatdb::profile::{
    D3d12Choice, D3dA8, DesktopScale, DllMode, PerfMode, PresentFilter, Renderer, ScreenDpi,
    Switch, Upscale, VkFeatures,
};
use vmmate_compatdb::{Resolved, Settings};

use crate::error::{Error, Result};

/// Call keys a profile may fill (each one also an explicit call argument that beats it).
pub const FILLED_KEYS: &[&str] = &[
    "d3d11", "d3d12", "d3d9", "d3d8", "ddraw", "d3d_ec", "locale", "hud",
];

/// `VMMATE_PROFILES=0` in the controller's environment: no profile applies to any launch or run
/// (the profiles-on/off A/B, and an escape hatch).
pub fn profiles_enabled() -> bool {
    switch_on(std::env::var("VMMATE_PROFILES").ok().as_deref())
}

/// A kill switch's value: only "0" turns it off.
fn switch_on(v: Option<&str>) -> bool {
    v != Some("0")
}

/// Whether a launch/run call applies profiles: the switch on and no `profile: false`.
pub fn call_wants_profile(a: &Value, enabled: bool) -> bool {
    enabled && a.get("profile").and_then(Value::as_bool) != Some(false)
}

/// Whether a launch/run installs runtimes first: never with `runtimes: false`, always with
/// `true` (the import check too), else only the ones its profile names.
pub fn wants_runtimes(asked: Option<bool>, profile_runtimes: &[String]) -> bool {
    match asked {
        Some(b) => b,
        None => !profile_runtimes.is_empty(),
    }
}

/// Largest engine `BUILD` file read.
const BUILD_MAX: u64 = 32;

/// The engine's build number (engine/BUILD, installed as `Contents/Resources/BUILD` of the
/// engine's Wine.app by engine/build-arm64.sh). 0 when absent or unreadable: range-scoped
/// profiles then do not apply (§3.2 A4).
pub fn engine_build(install_root: &Path) -> u64 {
    read_own(&install_root.join("Contents/Resources/BUILD"), BUILD_MAX)
        .ok()
        .and_then(|b| String::from_utf8(b).ok())
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(0)
}

/// The engine a layer was built on: its install path, BUILD number and the (size, mtime) of
/// its `vmmate-engine.json` manifest (an engine reinstalled without a BUILD bump differs).
pub fn engine_identity(install_root: &Path) -> String {
    use std::os::unix::fs::MetadataExt;
    let stamp =
        std::fs::symlink_metadata(install_root.join("Contents/Resources/vmmate-engine.json"))
            .map_or((0, 0), |m| (m.len(), m.mtime()));
    format!(
        "{}@{}:{}:{}",
        install_root.display(),
        engine_build(install_root),
        stamp.0,
        stamp.1
    )
}

pub(crate) fn read_own(p: &Path, cap: u64) -> std::io::Result<Vec<u8>> {
    use std::io::Read as _;
    use std::os::unix::fs::OpenOptionsExt;
    let f = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(p)?;
    let m = f.metadata()?;
    if !m.is_file() || m.len() > cap {
        return Err(std::io::Error::other(
            "not a regular file of the expected size",
        ));
    }
    let mut v = Vec::new();
    f.take(cap).read_to_end(&mut v)?;
    Ok(v)
}

/// One program's entry in the local record.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ExeRecord {
    /// The person's (or an agent's, in its own environments) choices: layer 5.
    #[serde(skip_serializing_if = "is_default")]
    pub settings: Settings,
    /// Learned choices (automatic revert, §3.7, deferred): layer 4.
    #[serde(skip_serializing_if = "is_default")]
    pub learned: Settings,
    /// Runtime ids installed for this program before a launch (M3).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub runtimes_installed: Vec<String>,
    /// The runtime licences a silent install accepted for the person before a launch (decided
    /// 2026-11-05), each as `install_dependency`'s `licence` named it, with when.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub runtime_licences: Vec<RuntimeLicence>,
}

/// One accepted runtime licence in the app's record: the runtime, its version, the installer's
/// sha256 and the licence's URL (docs/compat/licences.md has the licence text's sha256 too).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeLicence {
    pub runtime: String,
    pub version: String,
    pub installer_sha256: String,
    pub licence: String,
    pub licence_url: String,
    pub licence_text_sha256: String,
    pub at_ms: u64,
}

impl RuntimeLicence {
    /// From an install result's `licence`; None when it has none (VC++, WebView2) or a field is
    /// missing.
    fn from_install(v: &Value, at_ms: u64) -> Option<Self> {
        let l = &v["licence"];
        let f = |k: &str| l[k].as_str().map(str::to_string);
        Some(RuntimeLicence {
            runtime: f("runtime")?,
            version: f("version")?,
            installer_sha256: f("installer_sha256")?,
            licence: f("licence")?,
            licence_url: f("licence_url")?,
            licence_text_sha256: f("licence_text_sha256")?,
            at_ms,
        })
    }
}

/// Runtime licences kept per program in a record (the newest; an install runs only when its
/// runtime is missing).
const RECORD_LICENCES: usize = 32;

fn push_licence(e: &mut ExeRecord, l: RuntimeLicence) {
    e.runtime_licences.push(l);
    let over = e.runtime_licences.len().saturating_sub(RECORD_LICENCES);
    e.runtime_licences.drain(..over);
}

/// A silent runtime install is about to accept licence `l` for the person in environment `env`
/// (its installer `installer`, a file name): recorded under that installer in the environment's
/// record, then one line with the runtime and the licence's link in the app log (the controller's
/// log, `run/controller.log`). An error when the record cannot be written: the caller then runs
/// no installer.
pub fn accept_runtime_licence(
    home: &Path,
    env: &str,
    installer: &str,
    l: &RuntimeLicence,
) -> Result<()> {
    update_record(home, env, |rec, _| {
        push_licence(rec.exes.entry(exe_key(installer)).or_default(), l.clone());
    })?;
    eprintln!("vmmate: {}", licence_log_line(env, l));
    Ok(())
}

/// The app log's line for an accepted runtime licence.
fn licence_log_line(env: &str, l: &RuntimeLicence) -> String {
    if vmmate_store::consent::of_dependency(&l.runtime).is_some() {
        format!(
            "environment {env}: installed {} {} (the person agreed to the {} in the VMMate app: {}; \
             installer sha256 {}, licence text sha256 {})",
            l.runtime,
            l.version,
            l.licence,
            l.licence_url,
            l.installer_sha256,
            l.licence_text_sha256
        )
    } else {
        format!(
            "environment {env}: installed {} {} silently, accepting the {} for the person: {} \
             (installer sha256 {}, licence text sha256 {})",
            l.runtime,
            l.version,
            l.licence,
            l.licence_url,
            l.installer_sha256,
            l.licence_text_sha256
        )
    }
}

fn is_default<T: Default + PartialEq>(v: &T) -> bool {
    *v == T::default()
}

/// `<home>/apps/profiles/<env>.json`: the only per-title state vmmate keeps (§3.2). Keyed by
/// the program's file name, lower case. Written by the controller, mode 0600, never through a
/// link. `env_destroy` and "Remove vmmate data" delete it with the rest.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LocalRecord {
    pub exes: std::collections::BTreeMap<String, ExeRecord>,
}

/// Largest local record read, and most programs in one.
const RECORD_MAX: u64 = 1 << 20;
const RECORD_EXES: usize = 512;

pub fn record_path(home: &Path, env: &str) -> Result<PathBuf> {
    if env.is_empty()
        || env.len() > 64
        || !env
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(Error::InvalidArgument(format!("environment id {env:?}")));
    }
    Ok(home
        .join("apps")
        .join("profiles")
        .join(format!("{env}.json")))
}

/// A local record as read: its entries that parse and pass the checks, and the raw form of the
/// others (a newer build's field, a value out of bounds), which a write keeps as they are.
struct ReadRecord {
    rec: LocalRecord,
    kept: serde_json::Map<String, Value>,
}

/// `Ok(None)`: there is no record. `Err`: one is there but does not read as a whole (a link,
/// too big, not JSON, an unknown top-level field, too many programs).
fn read_record(home: &Path, env: &str) -> std::result::Result<Option<ReadRecord>, String> {
    let p = record_path(home, env).map_err(|e| e.to_string())?;
    let b = match read_own(&p, RECORD_MAX) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.to_string()),
    };
    let v: Value = serde_json::from_slice(&b).map_err(|e| e.to_string())?;
    let Some(top) = v.as_object() else {
        return Err("not an object".into());
    };
    if top.keys().any(|k| k != "exes") {
        return Err("unknown fields".into());
    }
    let exes = match top.get("exes") {
        None => serde_json::Map::new(),
        Some(Value::Object(m)) => m.clone(),
        Some(_) => return Err("exes is not an object".into()),
    };
    if exes.len() > RECORD_EXES {
        return Err(format!("more than {RECORD_EXES} programs"));
    }
    let mut out = ReadRecord {
        rec: LocalRecord::default(),
        kept: serde_json::Map::new(),
    };
    for (k, raw) in exes {
        match serde_json::from_value::<ExeRecord>(raw.clone()) {
            Ok(e) if e.settings.check().is_ok() && e.learned.check().is_ok() => {
                out.rec.exes.insert(k, e);
            }
            _ => {
                out.kept.insert(k, raw);
            }
        }
    }
    Ok(Some(out))
}

/// The local record of `env`: its entries that read (none when there is no record or it does
/// not read as a whole; an entry that does not read is left out).
pub fn load_record(home: &Path, env: &str) -> LocalRecord {
    match read_record(home, env) {
        Ok(Some(r)) => r.rec,
        _ => LocalRecord::default(),
    }
}

/// Change `env`'s local record with `f`: one writer at a time (this controller's and other
/// processes', a lock file beside the record), and never over a record that does not read as a
/// whole (refused); entries that do not read stay as they were unless `f` sets the program
/// (a downgrade or a bad entry used to make the next write save an empty
/// record over every override).
pub fn update_record<T>(
    home: &Path,
    env: &str,
    f: impl FnOnce(&mut LocalRecord, &mut serde_json::Map<String, Value>) -> T,
) -> Result<T> {
    with_record_lock(home, env, || update_locked(home, env, f))?
}

/// The record's file of what vmmate wrote as AppDefaults into `env` (appdefaults.rs), beside
/// the local record: the controller's own, outside the guest's tree, since the Steam
/// designation's scan trusts it (a state file in the environment could be
/// forged together with a matching DllOverrides value).
pub fn appdefaults_state(home: &Path, env: &str) -> Result<PathBuf> {
    Ok(record_dir(home, env)?.join(format!("{env}.appdefaults.json")))
}

/// Run `f` holding `env`'s record lock: one writer of its local record and AppDefaults state at a
/// time, in this controller (a mutex) and across processes (`flock` on `.<env>.lock` beside them).
pub(crate) fn with_record_lock<T>(home: &Path, env: &str, f: impl FnOnce() -> T) -> Result<T> {
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::io::AsRawFd as _;
    static WRITERS: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _g = WRITERS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let d = record_dir(home, env)?;
    let lock_path = d.join(format!(".{env}.lock"));
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&lock_path)
        .map_err(|e| Error::io_path("open", &lock_path, e))?;
    // SAFETY: flock on a descriptor this function owns; released when `lock` closes
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) } != 0 {
        return Err(Error::io_path(
            "lock",
            &lock_path,
            std::io::Error::last_os_error(),
        ));
    }
    Ok(f())
}

fn update_locked<T>(
    home: &Path,
    env: &str,
    f: impl FnOnce(&mut LocalRecord, &mut serde_json::Map<String, Value>) -> T,
) -> Result<T> {
    let ReadRecord { mut rec, mut kept } = match read_record(home, env) {
        Ok(Some(r)) => r,
        Ok(None) => ReadRecord {
            rec: LocalRecord::default(),
            kept: serde_json::Map::new(),
        },
        Err(e) => {
            return Err(Error::PolicyViolation(format!(
                "the local profile record of {env} does not read ({e}); it is not overwritten"
            )));
        }
    };
    let out = f(&mut rec, &mut kept);
    let mut exes = match serde_json::to_value(&rec) {
        Ok(Value::Object(mut m)) => match m.remove("exes") {
            Some(Value::Object(e)) => e,
            _ => serde_json::Map::new(),
        },
        _ => serde_json::Map::new(),
    };
    for (k, raw) in kept {
        exes.entry(k).or_insert(raw);
    }
    write_record(home, env, &json!({ "exes": exes }))?;
    Ok(out)
}

#[cfg(test)]
pub fn save_record(home: &Path, env: &str, r: &LocalRecord) -> Result<()> {
    let v = serde_json::to_value(r).map_err(|e| Error::InvalidArgument(e.to_string()))?;
    write_record(home, env, &v)
}

/// The record's folder, made if missing, never a link.
fn record_dir(home: &Path, env: &str) -> Result<PathBuf> {
    let p = record_path(home, env)?;
    let Some(d) = p.parent() else {
        return Err(Error::InvalidArgument("record path".into()));
    };
    std::fs::create_dir_all(d).map_err(|e| Error::io_path("create", d, e))?;
    if std::fs::symlink_metadata(d).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err(Error::PolicyViolation(format!("{} is a link", d.display())));
    }
    Ok(d.to_path_buf())
}

fn write_record(home: &Path, env: &str, v: &Value) -> Result<()> {
    if v["exes"].as_object().is_some_and(|m| m.len() > RECORD_EXES) {
        return Err(Error::InvalidArgument(format!(
            "at most {RECORD_EXES} programs per environment"
        )));
    }
    record_dir(home, env)?;
    let text = serde_json::to_vec_pretty(v).map_err(|e| Error::InvalidArgument(e.to_string()))?;
    write_own(&record_path(home, env)?, &text)
}

/// Replace the controller's own file `p` (its folder made and checked by the caller) with
/// `text`: a private temporary file beside it (mode 0600, never through a link), synced, renamed.
pub(crate) fn write_own(p: &Path, text: &[u8]) -> Result<()> {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt;
    let Some(d) = p.parent() else {
        return Err(Error::InvalidArgument("path".into()));
    };
    let tmp = d.join(format!(".vmmate-{}.tmp", crate::env::new_id()));
    let res = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&tmp)
        .and_then(|mut f| f.write_all(text).and_then(|()| f.sync_all()))
        .and_then(|()| std::fs::rename(&tmp, p));
    if let Err(e) = res {
        let _ = std::fs::remove_file(&tmp);
        return Err(Error::io_path("write", p, e));
    }
    Ok(())
}

/// The program's file name, lower case, from a `C:\` path or a name.
pub fn exe_key(exe: &str) -> String {
    exe.rsplit(['\\', '/']).next().unwrap_or(exe).to_lowercase()
}

/// Resolve the profile for program `exe` (its facts, when its file could be read) in an
/// environment whose local record is `rec`, on engine build `build`.
pub fn resolve(
    db: &vmmate_compatdb::Db,
    exe: &str,
    facts: Option<&ExeFacts>,
    build: u64,
    rec: &LocalRecord,
) -> Resolved {
    let key = exe_key(exe);
    let bare = ExeFacts {
        exe: key.clone(),
        ..ExeFacts::default()
    };
    let f = facts.unwrap_or(&bare);
    let r = rec.exes.get(&key);
    let empty = Settings::default();
    let learned = r.map_or(&empty, |r| &r.learned);
    let person = r.map_or(&empty, |r| &r.settings);
    let layers = [("local", learned), ("override", person)];
    match f.dir.as_deref() {
        Some(d) => vmmate_compatdb::resolve(db, f, &FsProbe(d), build, &layers),
        None => vmmate_compatdb::resolve(db, f, &NoDir, build, &layers),
    }
}

fn renderer_text(r: Renderer) -> Option<&'static str> {
    match r {
        Renderer::Auto => None,
        Renderer::Vmmate => Some("vmmate"),
        Renderer::Wine => Some("wine"),
    }
}

fn d3d12_text(r: D3d12Choice) -> Option<&'static str> {
    match r {
        D3d12Choice::Auto => None,
        D3d12Choice::Vmmate => Some("vmmate"),
        D3d12Choice::Wine => Some("wine"),
        D3d12Choice::None => Some("none"),
    }
}

/// The `WINEDLLOVERRIDES` letters of a load order.
pub fn mode_letters(m: DllMode) -> &'static str {
    match m {
        DllMode::NativeBuiltin => "n,b",
        DllMode::BuiltinNative => "b,n",
        DllMode::Native => "n",
        DllMode::Builtin => "b",
        DllMode::Disabled => "",
    }
}

/// What the applier did to one call: the call with the profile's values filled in, and the
/// `profile` object for the result.
pub struct Applied {
    pub call: Value,
    pub profile: Value,
    /// DLL load orders for the started process (`RunOptions::dll_overrides`).
    pub dlls: Vec<(String, &'static str)>,
    /// The exe is a store launcher: its children choose their own DLLs (§3.6).
    pub launcher: bool,
    /// Runtime ids the profile wants (the M3 plan).
    pub runtimes: Vec<String>,
    /// MetalFX upscaling, its scale and the present filter (`RunOptions::upscale`,
    /// `upscale_scale`, `present_filter`): no call argument names them, so the controller's
    /// `VMMATE_UPSCALE*` / `VMMATE_PRESENT_FILTER` environment is the layer above.
    pub upscale: Option<Upscale>,
    pub upscale_scale: Option<u8>,
    /// Performance mode (`RunOptions::perfmode`, `apply_perfmode`): the controller's
    /// `VMMATE_PERFMODE` is the layer above; every FPS of such a run is labelled.
    pub perfmode: Option<PerfMode>,
    pub present_filter: Option<PresentFilter>,
    /// A8_UNORM textures stored as R8 (`RunOptions::d3d_a8`): `VMMATE_D3D_A8_R8=1` for the
    /// launch unless the controller's environment sets the switch itself.
    pub d3d_a8: Option<D3dA8>,
    /// The Vulkan feature profile (switch `vk_features:<word>`, `RunOptions::vk_features`,
    /// runtime.rs `apply_vk_features`): the controller's `VMMATE_VK_FEATURES` is the layer above.
    pub vk_features: Option<VkFeatures>,
    /// Bypass the Vulkan interposer for this launch (switch `vk_layer:off`,
    /// `RunOptions::vk_layer_off`, runtime.rs `apply_vk_features`).
    pub vk_layer_off: bool,
    /// Desktop composition reported as off (switch `dwm:off`, `RunOptions::dwm_off`, runtime.rs
    /// `apply_dwm`): the controller's `VMMATE_DWM` is the layer above.
    pub dwm_off: bool,
    /// Window placement relative to the work area (switch `placement:work`,
    /// `RunOptions::placement_work`, runtime.rs `apply_placement`): the controller's
    /// `VMMATE_PLACEMENT` is the layer above.
    pub placement_work: bool,
    /// Full IEEE shader math (switch `math_safe`, `RunOptions::math_safe`, runtime.rs
    /// `apply_math_safe`): the controller's `VMMATE_MATH_SAFE` is the layer above.
    pub math_safe: bool,
    /// The title's DPI on a pixel-size Retina screen (switch `screen_dpi:<word>`,
    /// `RunOptions::screen_dpi`, runtime.rs `retina_pixel_dpi`).
    pub screen_dpi: Option<ScreenDpi>,
    /// The title's desktop size on a Retina screen (switch `desktop_scale:<word>`,
    /// `RunOptions::desktop_scale`, runtime.rs `point_desktop`).
    pub desktop_scale: Option<DesktopScale>,
}

/// Fill call `a` from `r`: each [`FILLED_KEYS`] key the call does not give, the arguments the
/// profile appends (before a `--`, never twice), and the DLL load orders (the profile's, then
/// the mod-loader proxies found next to the exe, §3.5). `proxies`: the facts' proxy DLLs.
/// The call key whose Direct3D path owns `dll` (lower case, no extension).
fn d3d_key_of(dll: &str) -> Option<&'static str> {
    Some(match dll {
        "dxgi" | "d3d11" | "d3d10" | "d3d10_1" | "d3d10core" => "d3d11",
        "d3d12" | "d3d12core" => "d3d12",
        "d3d9" => "d3d9",
        "d3d8" => "d3d8",
        "ddraw" => "ddraw",
        _ => return None,
    })
}

pub fn apply(r: &Resolved, a: &Value, proxies: &[String]) -> Applied {
    let mut call = a.clone();
    let mut prov = serde_json::Map::new();
    let given = |k: &str| a.get(k).is_some_and(|v| !v.is_null());
    let mut fill =
        |k: &str, v: Option<Value>, from: &str, prov: &mut serde_json::Map<String, Value>| {
            if given(k) {
                prov.insert(k.into(), json!({"value": a[k], "from": "call"}));
            } else if let Some(v) = v {
                if let Some(o) = call.as_object_mut() {
                    o.insert(k.into(), v.clone());
                }
                prov.insert(k.into(), json!({"value": v, "from": from}));
            }
        };
    macro_rules! renderer {
        ($k:literal, $f:expr) => {
            match &$f {
                Some(f) => fill(
                    $k,
                    renderer_text(f.value).map(Value::from),
                    &f.from,
                    &mut prov,
                ),
                None => fill($k, None, "", &mut prov),
            }
        };
    }
    renderer!("d3d11", r.d3d11);
    renderer!("d3d9", r.d3d9);
    renderer!("d3d8", r.d3d8);
    renderer!("ddraw", r.ddraw);
    match &r.d3d12 {
        Some(f) => fill(
            "d3d12",
            d3d12_text(f.value).map(Value::from),
            &f.from,
            &mut prov,
        ),
        None => fill("d3d12", None, "", &mut prov),
    }
    match &r.d3d_ec {
        Some(f) => fill("d3d_ec", Some(Value::Bool(f.value)), &f.from, &mut prov),
        None => fill("d3d_ec", None, "", &mut prov),
    }
    let mut unapplied = vec![];
    let mut vk_features = None;
    let mut vk_layer_off = false;
    let mut math_safe = false;
    let mut dwm_off = false;
    let mut placement_work = false;
    let mut screen_dpi = None;
    let mut desktop_scale = None;
    for s in &r.switches {
        match &s.value {
            Switch::Locale(l) => fill("locale", Some(json!(l)), &s.from, &mut prov),
            Switch::Hud => fill("hud", Some(json!(true)), &s.from, &mut prov),
            Switch::VkFeatures(v) => {
                vk_features = Some(*v);
                prov.insert(
                    "vk_features".into(),
                    json!({"value": v.text(), "from": s.from}),
                );
            }
            Switch::VkLayerOff => {
                vk_layer_off = true;
                prov.insert("vk_layer".into(), json!({"value": "off", "from": s.from}));
            }
            Switch::DwmOff => {
                dwm_off = true;
                prov.insert("dwm".into(), json!({"value": "off", "from": s.from}));
            }
            Switch::PlacementWork => {
                placement_work = true;
                prov.insert("placement".into(), json!({"value": "work", "from": s.from}));
            }
            Switch::MathSafe => {
                math_safe = true;
                prov.insert("math_safe".into(), json!({"value": true, "from": s.from}));
            }
            Switch::DesktopScale(d) => {
                desktop_scale = Some(*d);
                prov.insert(
                    "desktop_scale".into(),
                    json!({"value": d.text(), "from": s.from}),
                );
            }
            Switch::ScreenDpi(d) => {
                screen_dpi = Some(*d);
                prov.insert(
                    "screen_dpi".into(),
                    json!({"value": d.text(), "from": s.from}),
                );
            }
            // no controller path for these yet: reported, not applied
            other => unapplied.push(json!({"switch": other.text(), "from": s.from})),
        }
    }
    // vmmate's D3D12 presents through vmmate's D3D11: a profile's `d3d12: vmmate` applies only
    // next to an explicit `d3d11: vmmate` (the call's or the profile's); otherwise the default
    // stands (which is vmmate's D3D12 whenever the default D3D11 is vmmate's)
    if !given("d3d12")
        && call.get("d3d12").and_then(Value::as_str) == Some("vmmate")
        && call.get("d3d11").and_then(Value::as_str) != Some("vmmate")
        && let Some(o) = call.as_object_mut()
    {
        o.remove("d3d12");
        prov.remove("d3d12");
    }
    // arguments: appended before a `--`, skipping ones the call already has
    let mut args_added = vec![];
    if let Some(f) = &r.args {
        let mut cur: Vec<String> = call
            .get("args")
            .and_then(Value::as_array)
            .map(|v| {
                v.iter()
                    .filter_map(|x| x.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        let end = cur.iter().position(|x| x == "--").unwrap_or(cur.len());
        let mut at = end;
        for t in &f.value {
            if !cur[..at].iter().any(|c| c.eq_ignore_ascii_case(t)) {
                cur.insert(at, t.clone());
                at += 1;
                args_added.push(t.clone());
            }
        }
        if !args_added.is_empty() {
            if let Some(o) = call.as_object_mut() {
                o.insert("args".into(), json!(cur));
            }
            prov.insert("args".into(), json!({"value": args_added, "from": f.from}));
        }
    }
    // DLL load orders: the profile's, then proxies (mod loaders) unless turned off. A DLL of a
    // Direct3D path the call names itself stays that path's (explicit arguments win).
    let d3d_owned =
        |dll: &str| d3d_key_of(dll).is_some_and(|k| a.get(k).is_some_and(|v| !v.is_null()));
    let mut dlls: Vec<(String, &'static str)> = vec![];
    let mut dll_prov: Vec<Value> = vec![];
    for f in &r.dll {
        if d3d_owned(&f.value.name) {
            unapplied.push(json!({"dll": f.value.name, "from": f.from, "why": "the call names its Direct3D path"}));
            continue;
        }
        dlls.push((f.value.name.clone(), mode_letters(f.value.mode)));
        dll_prov
            .push(json!({"dll": f.value.name, "mode": f.value.mode.wine_value(), "from": f.from}));
    }
    if r.mod_loaders.value {
        for p in proxies {
            if d3d_owned(p) {
                unapplied.push(json!({"dll": p, "from": "mod_loader", "why": "the call names its Direct3D path"}));
                continue;
            }
            if !dlls.iter().any(|(n, _)| n == p) {
                dlls.push((p.clone(), "n,b"));
                dll_prov.push(json!({"dll": p, "mode": "native,builtin", "from": "mod_loader"}));
            }
        }
    }
    if !dll_prov.is_empty() {
        prov.insert("dll".into(), Value::Array(dll_prov));
    }
    let launcher = r.launcher.as_ref().is_some_and(|f| f.value);
    if let Some(f) = &r.launcher {
        prov.insert("launcher".into(), json!({"value": f.value, "from": f.from}));
    }
    let runtimes: Vec<String> = r.runtimes.iter().map(|f| f.value.clone()).collect();
    if !r.runtimes.is_empty() {
        prov.insert(
            "runtimes".into(),
            Value::Array(
                r.runtimes
                    .iter()
                    .map(|f| json!({"value": f.value, "from": f.from}))
                    .collect(),
            ),
        );
    }
    if r.mod_loaders.from != "default" {
        prov.insert(
            "mod_loaders".into(),
            json!({"value": r.mod_loaders.value, "from": r.mod_loaders.from}),
        );
    }
    if let Some(f) = &r.upscale {
        prov.insert(
            "upscale".into(),
            json!({"value": f.value.text(), "from": f.from}),
        );
    }
    if let Some(f) = &r.upscale_scale {
        prov.insert(
            "upscale_scale".into(),
            json!({"value": f.value, "from": f.from}),
        );
    }
    if let Some(f) = &r.perfmode {
        prov.insert(
            "perfmode".into(),
            json!({"value": f.value.text(), "from": f.from}),
        );
    }
    if let Some(f) = &r.present_filter {
        prov.insert(
            "present_filter".into(),
            json!({"value": f.value.text(), "from": f.from}),
        );
    }
    if let Some(f) = &r.d3d_a8 {
        prov.insert(
            "d3d_a8".into(),
            json!({"value": f.value.text(), "from": f.from}),
        );
    }
    let mut profile = json!({"fields": prov});
    let mut put = |k: &str, v: Value| profile[k] = v;
    if let Some(t) = &r.title {
        put("title", json!(t));
    }
    if let Some(m) = r.matched_by {
        put("matched_by", json!(m));
    }
    if let Some(m) = r.engine_family {
        put("engine_family", json!(m));
    }
    if let Some(t) = &r.engine_profile {
        put("engine_profile", json!(t));
    }
    for (k, v) in [
        ("ambiguous", &r.ambiguous),
        ("out_of_scope", &r.out_of_scope),
        ("ignored", &r.ignored),
    ] {
        if !v.is_empty() {
            put(k, json!(v));
        }
    }
    if !unapplied.is_empty() {
        put("not_applied", Value::Array(unapplied));
    }
    Applied {
        call,
        profile,
        dlls,
        launcher,
        runtimes,
        upscale: r.upscale.as_ref().map(|f| f.value),
        upscale_scale: r.upscale_scale.as_ref().map(|f| f.value),
        perfmode: r.perfmode.as_ref().map(|f| f.value),
        present_filter: r.present_filter.as_ref().map(|f| f.value),
        d3d_a8: r.d3d_a8.as_ref().map(|f| f.value),
        vk_features,
        vk_layer_off,
        math_safe,
        dwm_off,
        placement_work,
        screen_dpi,
        desktop_scale,
    }
}

/// The overrides a `profile_set` call gives (`overrides`: a [`Settings`] object; `null` or `{}`
/// clears them), checked as strictly as the DB's own profiles.
pub fn parse_overrides(v: Option<&Value>) -> Result<Settings> {
    let Some(v) = v.filter(|v| !v.is_null()) else {
        return Ok(Settings::default());
    };
    let s: Settings = serde_json::from_value(v.clone())
        .map_err(|e| Error::InvalidArgument(format!("overrides: {e}")))?;
    s.check()
        .map_err(|e| Error::InvalidArgument(format!("overrides: {e}")))?;
    if s.runtimes
        .iter()
        .any(|r| crate::fetch::dependency(r).is_none())
    {
        return Err(Error::InvalidArgument(format!(
            "overrides: runtimes are ids of {:?}",
            crate::fetch::dependency_ids()
        )));
    }
    Ok(s)
}

/// Add the profile's DLL load orders to a command's `WINEDLLOVERRIDES`, after the Direct3D
/// entries: each name is taken out of any earlier entry first, so the profile's order is the
/// only one for it. `launcher`: a store launcher keeps only the entries the engine's own
/// command had (`base`) plus `explorer.exe=b` (§3.6 A1): no per-DLL choice reaches the games
/// it starts, which take theirs from AppDefaults.
pub fn overrides_value(
    cur: Option<&str>,
    base: Option<&str>,
    dlls: &[(String, &str)],
    launcher: bool,
) -> Option<String> {
    let src = if launcher { base } else { cur };
    let mut parts: Vec<(Vec<String>, String)> = src
        .unwrap_or("")
        .split(';')
        .filter(|p| !p.is_empty())
        .map(|p| match p.split_once('=') {
            Some((names, mode)) => (
                names.split(',').map(str::to_string).collect(),
                mode.to_string(),
            ),
            None => (p.split(',').map(str::to_string).collect(), String::new()),
        })
        .collect();
    if launcher {
        let had_explorer = cur.unwrap_or("").split(';').any(|p| p == "explorer.exe=b");
        if had_explorer
            && !parts
                .iter()
                .any(|(n, m)| n == &["explorer.exe"] && m == "b")
        {
            parts.push((vec!["explorer.exe".into()], "b".into()));
        }
    } else {
        for (name, mode) in dlls {
            for (names, _) in &mut parts {
                names.retain(|n| !n.eq_ignore_ascii_case(name));
            }
            parts.push((vec![name.clone()], (*mode).to_string()));
        }
    }
    let s = parts
        .into_iter()
        .filter(|(n, _)| !n.is_empty())
        .map(|(n, m)| format!("{}={m}", n.join(",")))
        .collect::<Vec<_>>()
        .join(";");
    (!s.is_empty()).then_some(s)
}

/// The program's host path and facts in environment `env` (`None` facts: not a readable file,
/// or a path through a link: the folder is the guest's). A program the controller staged
/// (`fetch::is_staged`: an installer, the trusted helpers) has no proxies, whatever lies beside
/// it: a DLL found there is never the program's to load first (staging gives each
/// installer a fresh folder too).
fn facts_in(dir: &Path, exe: &str) -> Option<std::sync::Arc<ExeFacts>> {
    let host = crate::engine::dos_to_host(dir, exe).ok()?;
    crate::env::no_symlinks_in_parents(dir, &host).ok()?;
    let facts = vmmate_compatdb::facts::cached(&host)?;
    if facts.proxies.is_empty() || !crate::fetch::is_staged(dir, exe) {
        return Some(facts);
    }
    Some(std::sync::Arc::new(ExeFacts {
        proxies: vec![],
        ..(*facts).clone()
    }))
}

/// DLLs beside a program [`uses_d3d`] reads at most, the bytes it reads from them in all, and the
/// largest program or DLL it reads (880 row 205 L2: the import tables only, no hash, no cache).
const D3D_SIBLINGS: usize = 32;
const D3D_SIBLING_BYTES: u64 = 64 << 20;
const D3D_IMAGE_MAX: u64 = 64 << 20;

/// The Direct3D and DirectDraw DLLs (and DXGI) a game imports.
fn d3d_dll(name: &str) -> bool {
    matches!(
        name,
        "d3d12.dll"
            | "d3d11.dll"
            | "d3d10.dll"
            | "d3d10_1.dll"
            | "d3d9.dll"
            | "d3d8.dll"
            | "ddraw.dll"
            | "dxgi.dll"
    )
}

/// UI toolkits whose own drawing imports Direct3D (Qt's RHI, ANGLE, CEF): a program that
/// imports one draws its interface with it, which makes it no game (880 row 205 L3).
fn ui_toolkit_dll(name: &str) -> bool {
    (name.starts_with("qt") && name.contains("gui"))
        || matches!(name, "libglesv2.dll" | "libegl.dll" | "libcef.dll")
}

/// The DLL names (lower case; delay-loaded too) the PE file at `p` (below the environment `dir`)
/// imports, reading at most `cap` bytes through `guestfs` (no link followed on the way: the
/// folders are the guest's; None: not a regular file there, larger, or not a PE).
fn pe_imports(dir: &Path, p: &Path, cap: u64) -> Option<Vec<String>> {
    pe_imports_of(&crate::guestfs::read_capped(dir, p, cap).ok()?)
}

/// [`pe_imports`] of a PE image's bytes.
fn pe_imports_of(bytes: &[u8]) -> Option<Vec<String>> {
    use vmmate_pe::imports::{DelayImports, Imports};
    let pe = vmmate_pe::Pe::parse(bytes).ok()?;
    let mut out: Vec<String> = Imports::new(&pe)
        .flatten()
        .map(|i| String::from_utf8_lossy(i.dll).to_ascii_lowercase())
        .collect();
    out.extend(
        DelayImports::new(&pe)
            .flatten()
            .map(|i| String::from_utf8_lossy(i.dll).to_ascii_lowercase()),
    );
    Some(out)
}

/// Whether program `exe` in the environment at `dir` draws with Direct3D or DirectDraw, for
/// runtime.rs `retina_pixel_dpi`: its own imports, an engine family its facts name (Unity,
/// Unreal, ...), or the imports of a DLL beside it that it imports itself (Heaven.exe imports no
/// Direct3D: its renderer Unigine_x86.dll does). A program importing a UI toolkit
/// ([`ui_toolkit_dll`]) never counts through a DLL, and DLLs it does not import are not read.
/// At most [`D3D_SIBLINGS`] DLLs and [`D3D_SIBLING_BYTES`] bytes, regular files only (links,
/// folders and oversized files read as no imports). Works with profiles off.
pub(crate) fn uses_d3d(dir: &Path, exe: &str) -> bool {
    let Some(f) = facts_in(dir, exe) else {
        return false;
    };
    if f.graphics
        .iter()
        .any(|g| matches!(*g, "d3d12" | "d3d11" | "d3d10" | "d3d9" | "d3d8" | "ddraw"))
        || f.engine_family.is_some()
    {
        return true;
    }
    let Ok(host) = crate::engine::dos_to_host(dir, exe) else {
        return false;
    };
    let (Some(folder), Some(imports)) = (host.parent(), pe_imports(dir, &host, D3D_IMAGE_MAX))
    else {
        return false;
    };
    if imports.iter().any(|d| ui_toolkit_dll(d)) {
        return false;
    }
    imported_sibling(dir, folder, &imports, |i| i.iter().any(|d| d3d_dll(d))).is_some()
}

/// Names [`imported_sibling`] reads from a program's folder at most.
const SIBLING_NAMES: usize = 8192;

/// The first DLL in `folder` (a program's, below the environment `dir`) that the program imports
/// (`imports`) whose own imports satisfy `hit`, by its file name: the folder listed and the DLLs
/// read through `guestfs` (no link followed, the folder's path included), at most
/// [`D3D_SIBLINGS`] DLLs, [`D3D_SIBLING_BYTES`] bytes and [`SIBLING_NAMES`] names; links,
/// folders and oversized files read as no imports; DLLs it does not import are not read.
fn imported_sibling(
    dir: &Path,
    folder: &Path,
    imports: &[String],
    hit: impl Fn(&[String]) -> bool,
) -> Option<String> {
    let fd = crate::guestfs::open_dir(dir, folder).ok()?;
    let names = crate::guestfs::list_at_max(&fd, folder, SIBLING_NAMES).ok()?;
    let mut budget = D3D_SIBLING_BYTES;
    names
        .iter()
        .filter_map(|n| n.to_str().ok())
        .filter(|n| imports.contains(&n.to_ascii_lowercase()))
        .take(D3D_SIBLINGS)
        .find(|n| {
            let Ok(bytes) = crate::guestfs::read_capped(dir, &folder.join(n), budget) else {
                return false;
            };
            budget -= bytes.len() as u64;
            pe_imports_of(&bytes).is_some_and(|i| hit(&i))
        })
        .map(str::to_string)
}

/// What says a game ships DLSS itself ([`dlss_signal`], docs/designs/perfmode.md PM4): only then
/// does it see an NVIDIA GPU under the person's `auto` setting.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum DlssSignal {
    /// A DLSS runtime (`nvngx_dlss*.dll`, Streamline's `sl.dlss*.dll`) in the game's own files:
    /// its name as found.
    File(String),
    /// The program, or a DLL beside it that it imports, imports `_nvngx.dll`: the importer.
    Import(String),
    /// Neither, in the whole bounded walk.
    None,
    /// The walk's entry budget ran out first: no signal.
    Budget,
}

impl DlssSignal {
    pub(crate) fn found(&self) -> bool {
        matches!(self, DlssSignal::File(_) | DlssSignal::Import(_))
    }

    /// For the launch's log line.
    pub(crate) fn text(&self) -> String {
        match self {
            DlssSignal::File(n) => format!("file {n}"),
            DlssSignal::Import(n) => format!("import {n}"),
            DlssSignal::None => "none".into(),
            DlssSignal::Budget => "budget".into(),
        }
    }
}

/// How deep below a game's root [`bfs_walk`] lists folders: Unreal's plugin layout
/// `Engine/Plugins/Runtime/Nvidia/DLSS/Binaries/ThirdParty/Win64` is 8 deep.
const GAME_WALK_DEPTH: usize = 8;
/// Steps such a walk takes in all (each name read and each folder opened counts once):
/// exhausted means no DLSS signal.
const GAME_WALK_ENTRIES: usize = 8192;

/// Folders a program sits in that are not the game's root (`<Game>/Binaries/Win64`, `bin`, ...):
/// [`dlss_signal`] climbs out of them.
fn bin_like_dir(name: &str) -> bool {
    ["win64", "win32", "x64", "x86", "bin", "bin64", "binaries"]
        .iter()
        .any(|b| name.eq_ignore_ascii_case(b))
}

/// Folders that never hold a game's DLLs (assets, saves, logs): [`dlss_signal`] does not enter them.
fn no_dll_dir(name: &str) -> bool {
    [
        "content", "paks", "movies", "saved", "logs", "shaders", "media", "data",
    ]
    .iter()
    .any(|b| name.eq_ignore_ascii_case(b))
}

/// A DLSS runtime's file name: `nvngx_dlss*.dll` (DLSS, frame generation, ray reconstruction) or
/// Streamline's `sl.dlss*.dll`, any case. `sl.interposer.dll` or nvapi alone do not count: a
/// Reflex-only game has them.
fn dlss_file(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    (n.starts_with("nvngx_dlss") || n.starts_with("sl.dlss")) && n.ends_with(".dll")
}

/// Whether program `exe` in the environment at `dir` ships DLSS itself (docs/designs/perfmode.md
/// PM4), from the game's own files, never a list of titles:
/// 1. it, or a DLL beside it that it imports ([`imported_sibling`]), imports `_nvngx.dll`;
/// 2. a regular file [`dlss_file`] in its tree. The root is the program's folder, climbed out of
///    bin-like folders ([`bin_like_dir`]: `<Game>/Binaries/Win64` -> `<Game>`) and, for an Unreal
///    program (its facts' engine family), one more level when that folder holds `Engine/`; never
///    `drive_c` itself or above it (no walk then). The walk is breadth-first (a folder's names
///    before anything below it), at most [`GAME_WALK_DEPTH`] deep and [`GAME_WALK_ENTRIES`] steps,
///    skips [`no_dll_dir`] folders, and goes through `guestfs` descriptors: no link is followed,
///    the root's path included.
///
/// The guest can forge the signal; harmless: it only shows that game an emulated NVIDIA identity.
pub(crate) fn dlss_signal(dir: &Path, exe: &str) -> DlssSignal {
    let Some(facts) = facts_in(dir, exe) else {
        return DlssSignal::None;
    };
    let Ok(host) = crate::engine::dos_to_host(dir, exe) else {
        return DlssSignal::None;
    };
    let Some(folder) = host.parent() else {
        return DlssSignal::None;
    };
    let nvngx = |i: &[String]| i.iter().any(|d| d == "_nvngx.dll");
    if let Some(i) = pe_imports(dir, &host, D3D_IMAGE_MAX) {
        if nvngx(&i) {
            return DlssSignal::Import(facts.exe.clone());
        }
        if let Some(dll) = imported_sibling(dir, folder, &i, nvngx) {
            return DlssSignal::Import(dll);
        }
    }
    let drive_c = dir.join("drive_c");
    let below = |p: &Path| p != drive_c.as_path() && p.starts_with(&drive_c);
    let mut root = folder.to_path_buf();
    while root
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(bin_like_dir)
        && root.parent().is_some_and(below)
    {
        root.pop();
    }
    if facts.engine_family == Some("unreal")
        && let Some(up) = root.parent().filter(|p| below(p))
        && crate::guestfs::open_dir(dir, &up.join("Engine")).is_ok()
    {
        root = up.to_path_buf();
    }
    if !below(&root) {
        return DlssSignal::None;
    }
    let Ok(top) = crate::guestfs::open_dir(dir, &root) else {
        return DlssSignal::None;
    };
    dlss_walk(&top, &root, GAME_WALK_ENTRIES)
}

/// Outcome of a bounded breadth-first walk below a guest directory.
enum WalkStop<T> {
    Done(T),
    Exhausted,
    Budget,
}

/// Breadth-first walk below the open folder `top` (`shown`: its path, for errors), taking at most
/// `budget` steps (each name read and each folder opened counts once), without following symlinks,
/// reusing the open ancestor chain across sibling folders so it holds at most `GAME_WALK_DEPTH`
/// descriptors. `stop` is asked before each folder and ends the walk as a spent budget does.
fn bfs_walk<T>(
    top: &std::os::fd::OwnedFd,
    shown: &Path,
    budget: usize,
    stop: impl Fn() -> bool,
    mut enter_dir: impl FnMut(&str) -> bool,
    mut on_file: impl FnMut(&[std::ffi::OsString], &str) -> Option<T>,
) -> WalkStop<T> {
    use std::ffi::{OsStr, OsString};
    use std::os::fd::{AsRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    let mut left = budget;
    let mut queue = std::collections::VecDeque::from([Vec::<OsString>::new()]);
    let mut chain: Vec<(OsString, OwnedFd)> = Vec::new();
    'folders: while let Some(path) = queue.pop_front() {
        if stop() {
            return WalkStop::Budget;
        }
        let same = chain
            .iter()
            .zip(&path)
            .take_while(|((a, _), b)| a == *b)
            .count();
        chain.truncate(same);
        for n in &path[same..] {
            if left == 0 {
                return WalkStop::Budget;
            }
            left -= 1;
            let base = chain.last().map_or(top, |(_, fd)| fd);
            let Ok(Some(fd)) = crate::guestfs::open_sub(base, n, shown) else {
                continue 'folders;
            };
            chain.push((n.clone(), fd));
        }
        let fd = chain.last().map_or(top, |(_, fd)| fd);
        let Ok(names) = crate::guestfs::list_at_max(fd, shown, left) else {
            continue;
        };
        left -= names.len();
        for n in &names {
            // SAFETY: zeroed stat is a valid out buffer; `fd` is open, `n` NUL-terminated.
            let mut st: libc::stat = unsafe { std::mem::zeroed() };
            // SAFETY: as above; the entry itself is read (a link is a link).
            if unsafe {
                libc::fstatat(
                    fd.as_raw_fd(),
                    n.as_ptr(),
                    &mut st,
                    libc::AT_SYMLINK_NOFOLLOW,
                )
            } != 0
            {
                continue;
            }
            let name = OsStr::from_bytes(n.to_bytes());
            let text = name.to_string_lossy();
            match st.st_mode & libc::S_IFMT {
                libc::S_IFREG => {
                    if let Some(hit) = on_file(&path, &text) {
                        return WalkStop::Done(hit);
                    }
                }
                libc::S_IFDIR if path.len() < GAME_WALK_DEPTH && enter_dir(&text) => {
                    let mut sub = path.clone();
                    sub.push(name.to_os_string());
                    queue.push_back(sub);
                }
                _ => {}
            }
        }
        if left == 0 {
            return WalkStop::Budget;
        }
    }
    WalkStop::Exhausted
}

/// The breadth-first walk of [`dlss_signal`] below the open folder `top`.
fn dlss_walk(top: &std::os::fd::OwnedFd, shown: &Path, budget: usize) -> DlssSignal {
    match bfs_walk(
        top,
        shown,
        budget,
        || false,
        |text| !no_dll_dir(text),
        |_, text| dlss_file(text).then(|| text.to_string()),
    ) {
        WalkStop::Done(n) => DlssSignal::File(n),
        WalkStop::Exhausted => DlssSignal::None,
        WalkStop::Budget => DlssSignal::Budget,
    }
}

const DIRECTX_MAX_FX: usize = 64;
const DIRECTX_MAX_PE: usize = 256;
const DIRECTX_FX_FILE_MAX: u64 = 256 * 1024;
const DIRECTX_FX_TOTAL_MAX: u64 = 4 * 1024 * 1024;
const DIRECTX_PE_TOTAL_MAX: u64 = 256 * 1024 * 1024;
/// The longest the search may hold up a start.
#[cfg(not(test))]
fn directx_time_max() -> std::time::Duration {
    std::time::Duration::from_millis(500)
}
/// Unit tests check what the search finds, on busy Macs too, or set the limit themselves.
#[cfg(test)]
fn directx_time_max() -> std::time::Duration {
    TEST_DIRECTX_TIME.get()
}
#[cfg(test)]
thread_local! {
    static TEST_DIRECTX_TIME: std::cell::Cell<std::time::Duration> =
        const { std::cell::Cell::new(std::time::Duration::from_secs(60)) };
}

/// The DirectX search ran out of time before it found anything.
#[derive(Debug, PartialEq, Eq)]
struct DirectxTimeout;

/// Roots too broad to scan for a single game's Direct3D 9 effects: `drive_c`, `C:\windows` (and
/// anything below it), `C:\Program Files`, `C:\Program Files (x86)`, `C:\users`,
/// `C:\users\<name>`, and any folder directly under `C:\users\<name>` (Desktop, Downloads, etc.).
fn forbidden_directx_root(drive_c: &Path, root: &Path) -> bool {
    let Ok(rel) = root.strip_prefix(drive_c) else {
        return true;
    };
    let comps: Vec<String> = rel
        .components()
        .filter_map(|c| match c {
            std::path::Component::Normal(n) => Some(n.to_string_lossy().to_ascii_lowercase()),
            _ => None,
        })
        .collect();
    match comps.as_slice() {
        [] => true,
        [a, ..] if a == "windows" => true,
        [a] if matches!(
            a.as_str(),
            "program files" | "program files (x86)" | "users"
        ) =>
        {
            true
        }
        [a, _] | [a, _, _] if a == "users" => true,
        _ => false,
    }
}

/// Whether `bytes` (ASCII/UTF-8, or UTF-16LE with BOM) contains both whole words `technique`
/// (excluding `technique10`/`technique11`) and `compile`, ASCII case-insensitive, outside `//`
/// and `/* */` comments.
fn is_d3d9_fx(bytes: &[u8]) -> bool {
    let decoded;
    let data: &[u8] = if bytes.starts_with(&[0xff, 0xfe]) {
        decoded = bytes[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| {
                let u = u16::from_le_bytes(*c);
                if u < 0x80 { u as u8 } else { 0x80 }
            })
            .collect::<Vec<u8>>();
        &decoded
    } else {
        bytes
    };
    let mut i = 0;
    let n = data.len();
    let mut has_technique = false;
    let mut has_compile = false;
    let is_ident = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    while i < n {
        let b = data[i];
        if b == b'/' && i + 1 < n {
            if data[i + 1] == b'/' {
                i += 2;
                while i < n && data[i] != b'\n' {
                    i += 1;
                }
                continue;
            }
            if data[i + 1] == b'*' {
                i += 2;
                while i + 1 < n && !(data[i] == b'*' && data[i + 1] == b'/') {
                    i += 1;
                }
                i = if i + 1 < n { i + 2 } else { n };
                continue;
            }
        }
        if is_ident(b) {
            let start = i;
            while i < n && is_ident(data[i]) {
                i += 1;
            }
            let word = &data[start..i];
            if word.eq_ignore_ascii_case(b"technique") {
                has_technique = true;
            } else if word.eq_ignore_ascii_case(b"compile") {
                has_compile = true;
            }
            if has_technique && has_compile {
                return true;
            }
            continue;
        }
        i += 1;
    }
    false
}

/// Whether `name` (already ASCII lowercase) is `d3dx9_24.dll`..=`d3dx9_43.dll`.
fn is_d3dx9_dll(name: &str) -> bool {
    let Some(num) = name
        .strip_prefix("d3dx9_")
        .and_then(|s| s.strip_suffix(".dll"))
    else {
        return false;
    };
    num.len() == 2 && num.parse::<u32>().is_ok_and(|n| (24..=43).contains(&n))
}

fn read_guest_prefix(dir: &Path, path: &Path, cap: u64) -> Option<Vec<u8>> {
    use std::io::Read as _;
    let f = crate::guestfs::open_file(dir, path).ok()?;
    let mut buf = Vec::new();
    f.take(cap).read_to_end(&mut buf).ok()?;
    Some(buf)
}

#[derive(Default)]
struct DirectxDllCache {
    dirs: std::collections::HashMap<PathBuf, std::collections::HashMap<String, String>>,
    files: std::collections::HashMap<(PathBuf, String), Option<(u16, bool)>>,
}

/// Whether `folder` (below `dir`) holds a real (non-Wine-placeholder) PE of `machine` named
/// `dll_lower` (case-insensitive), without following links. Uses `cache` so each folder is listed
/// and each `(folder, name)` file is probed at most once per scan.
fn folder_has_real_dll(
    dir: &Path,
    folder: &Path,
    dll_lower: &str,
    machine: u16,
    cache: &mut DirectxDllCache,
) -> bool {
    let listing = cache.dirs.entry(folder.to_path_buf()).or_insert_with(|| {
        let mut map = std::collections::HashMap::new();
        if let Ok(fd) = crate::guestfs::open_dir(dir, folder)
            && let Ok(names) = crate::guestfs::list_at_max(&fd, folder, SIBLING_NAMES)
        {
            for n in names {
                if let Ok(s) = n.to_str() {
                    map.entry(s.to_ascii_lowercase())
                        .or_insert_with(|| s.to_string());
                }
            }
        }
        map
    });
    let Some(real_name) = listing.get(dll_lower) else {
        return false;
    };
    let key = (folder.to_path_buf(), dll_lower.to_string());
    let probed = *cache.files.entry(key).or_insert_with(|| {
        let f = crate::guestfs::open_file(dir, &folder.join(real_name)).ok()?;
        crate::fetch::pe_machine_of(f)
    });
    matches!(probed, Some((m, false)) if m == machine)
}

/// Whether program `exe` in the environment at `dir` ships Direct3D 9 `.fx`/`.fxh` effects and a
/// PE importing `d3dx9_24..=43.dll` without bringing its own real copy of that DLL: returns the
/// DirectX dependency id (`directx-jun2010` or `directx-jun2010-x64`, preferring `-x64` if both
/// exist). Works for non-PE launchers (such as `.cmd` scripts). Read-only and bounded, in time
/// too: out of time, the answer is what this controller found for the program before, and
/// [`DirectxTimeout`] without that.
fn directx_search(
    dir: &Path,
    exe: &str,
) -> std::result::Result<Option<&'static str>, DirectxTimeout> {
    let found = directx_need_in(
        dir,
        exe,
        GAME_WALK_ENTRIES,
        DIRECTX_FX_TOTAL_MAX,
        DIRECTX_PE_TOTAL_MAX,
        directx_time_max(),
    );
    directx_remembered(dir, exe, found)
}

/// Remembers what the DirectX search found, so a slow disk can't make the start after "Agree and
/// Install" miss the need the question was asked for.
fn directx_remembered(
    dir: &Path,
    exe: &str,
    found: std::result::Result<Option<&'static str>, DirectxTimeout>,
) -> std::result::Result<Option<&'static str>, DirectxTimeout> {
    type Found = std::collections::BTreeMap<(PathBuf, String), &'static str>;
    static FOUND: std::sync::Mutex<Found> = std::sync::Mutex::new(Found::new());
    let mut map = FOUND.lock().unwrap_or_else(|e| e.into_inner());
    let key = (dir.to_path_buf(), exe.to_ascii_lowercase());
    match found {
        Ok(Some(id)) => {
            map.insert(key, id);
            Ok(Some(id))
        }
        Ok(None) => {
            map.remove(&key);
            Ok(None)
        }
        Err(DirectxTimeout) => {
            eprintln!("vmmate: the DirectX search in {exe}'s folder ran out of time");
            map.get(&key).copied().map(Some).ok_or(DirectxTimeout)
        }
    }
}

/// The program's folder, the game's folder the DirectX search starts in, and that folder opened.
fn directx_root(dir: &Path, exe: &str) -> Option<(PathBuf, PathBuf, std::os::fd::OwnedFd)> {
    let host = crate::engine::dos_to_host(dir, exe).ok()?;
    let exe_folder = host.parent()?.to_path_buf();
    // Verify exe_folder itself is a real directory with no symlinked parents.
    crate::guestfs::open_dir(dir, &exe_folder).ok()?;
    let drive_c = dir.join("drive_c");
    let below = |p: &Path| p != drive_c.as_path() && p.starts_with(&drive_c);
    let mut root = exe_folder.clone();
    while root
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(bin_like_dir)
        && root.parent().is_some_and(below)
    {
        root.pop();
    }
    if forbidden_directx_root(&drive_c, &root) {
        return None;
    }
    let top = crate::guestfs::open_dir(dir, &root).ok()?;
    Some((exe_folder, root, top))
}

fn directx_need_in(
    dir: &Path,
    exe: &str,
    walk_budget: usize,
    mut fx_budget: u64,
    mut pe_budget: u64,
    limit: std::time::Duration,
) -> std::result::Result<Option<&'static str>, DirectxTimeout> {
    let start = std::time::Instant::now();
    let late = || start.elapsed() >= limit;
    let Some((exe_folder, root, top)) = directx_root(dir, exe) else {
        return Ok(None);
    };
    let mut fx_files: Vec<PathBuf> = Vec::new();
    let mut pe_files: Vec<PathBuf> = Vec::new();
    let _ = bfs_walk(
        &top,
        &root,
        walk_budget,
        late,
        |_| true,
        |rel_dir, name| {
            let lower = name.to_ascii_lowercase();
            let push = |out: &mut Vec<PathBuf>| {
                let mut p = PathBuf::new();
                for seg in rel_dir {
                    p.push(seg);
                }
                p.push(name);
                out.push(p);
            };
            if (lower.ends_with(".fx") || lower.ends_with(".fxh"))
                && fx_files.len() < DIRECTX_MAX_FX
            {
                push(&mut fx_files);
            } else if (lower.ends_with(".exe") || lower.ends_with(".dll"))
                && pe_files.len() < DIRECTX_MAX_PE
            {
                push(&mut pe_files);
            }
            (late() || (fx_files.len() >= DIRECTX_MAX_FX && pe_files.len() >= DIRECTX_MAX_PE))
                .then_some(())
        },
    );

    let mut has_fx = false;
    for rel in &fx_files {
        if late() {
            return Err(DirectxTimeout);
        }
        if fx_budget == 0 {
            break;
        }
        let limit = fx_budget.min(DIRECTX_FX_FILE_MAX);
        let Some(bytes) = read_guest_prefix(dir, &root.join(rel), limit) else {
            continue;
        };
        fx_budget = fx_budget.saturating_sub(bytes.len() as u64);
        if is_d3d9_fx(&bytes) {
            has_fx = true;
            break;
        }
    }
    if !has_fx {
        return if late() {
            Err(DirectxTimeout)
        } else {
            Ok(None)
        };
    }

    let mut saw_i386 = false;
    let mut dll_cache = DirectxDllCache::default();
    for rel in &pe_files {
        if pe_budget == 0 || late() {
            break;
        }
        let full = root.join(rel);
        let Ok(f) = crate::guestfs::open_file(dir, &full) else {
            continue;
        };
        let Some((machine, imports)) =
            crate::importcheck::pe_machine_and_imports_file(&f, &mut pe_budget)
        else {
            continue;
        };
        if machine != crate::fetch::IMAGE_FILE_MACHINE_I386
            && machine != crate::fetch::IMAGE_FILE_MACHINE_AMD64
        {
            continue;
        }
        let matched: std::collections::BTreeSet<&str> = imports
            .iter()
            .map(String::as_str)
            .filter(|&dll| is_d3dx9_dll(dll))
            .collect();
        let importer_dir = full.parent().unwrap_or(&root);
        let needs_dx = matched.iter().any(|&dll| {
            !folder_has_real_dll(dir, importer_dir, dll, machine, &mut dll_cache)
                && (importer_dir == exe_folder
                    || !folder_has_real_dll(dir, &exe_folder, dll, machine, &mut dll_cache))
        });
        if needs_dx {
            if machine == crate::fetch::IMAGE_FILE_MACHINE_AMD64 {
                return Ok(Some(crate::fetch::DIRECTX_JUN2010_X64.pin.id));
            }
            saw_i386 = true;
        }
    }
    if saw_i386 {
        Ok(Some(crate::fetch::DIRECTX_JUN2010.pin.id))
    } else if late() {
        Err(DirectxTimeout)
    } else {
        Ok(None)
    }
}

/// What a launch's program is, for performance mode's game-window rule (docs/designs/perfmode.md
/// PM3: upscaling is never applied to a non-game app).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GameEvidence {
    /// Its facts name an engine family, a store's game id or Vulkan (checked first), or it draws
    /// with Direct3D/DirectDraw ([`uses_d3d`]) and imports no UI toolkit.
    Game,
    /// No game fact and a UI toolkit import ([`ui_toolkit_dll`]), or facts that show no graphics
    /// API, engine or store: an application.
    NotGame,
    /// No facts (unreadable, a link), or OpenGL alone: not decided here.
    Unknown,
}

/// [`GameEvidence`] of program `exe` in the environment at `dir`.
pub(crate) fn game_evidence(dir: &Path, exe: &str) -> GameEvidence {
    let Some(f) = facts_in(dir, exe) else {
        return GameEvidence::Unknown;
    };
    if f.engine_family.is_some()
        || f.steam_appid.is_some()
        || f.gog_id.is_some()
        || f.epic.is_some()
        || f.graphics.contains(&"vulkan")
    {
        return GameEvidence::Game;
    }
    let toolkit = crate::engine::dos_to_host(dir, exe)
        .ok()
        .and_then(|h| pe_imports(dir, &h, D3D_IMAGE_MAX))
        .is_some_and(|i| i.iter().any(|d| ui_toolkit_dll(d)));
    if toolkit {
        return GameEvidence::NotGame;
    }
    if uses_d3d(dir, exe) {
        return GameEvidence::Game;
    }
    if f.graphics.is_empty() {
        GameEvidence::NotGame
    } else {
        GameEvidence::Unknown
    }
}

/// Resolve and apply the profile of a launch/run call `a` (`env`, `exe`). `None`: profiles are
/// off (`VMMATE_PROFILES=0`, or the call's `profile: false`), or the environment is unknown
/// (the launch itself then reports that).
pub fn for_call(rt: &crate::runtime::Runtime, a: &Value) -> Option<Applied> {
    if !call_wants_profile(a, profiles_enabled()) {
        return None;
    }
    let env = a.get("env")?.as_str()?;
    let exe = a.get("exe")?.as_str()?;
    let meta = rt.meta(env).ok()?;
    let facts = facts_in(&meta.dir, exe);
    let db = crate::mcp::compat_db(rt.home());
    let build = engine_build(rt.engine_install_root());
    let rec = load_record(rt.home(), env);
    let r = resolve(&db, exe, facts.as_deref(), build, &rec);
    let proxies = proxies_for(rt, env, &r, facts.as_deref());
    let mut applied = apply(&r, a, &proxies);
    applied.profile["engine_build"] = json!(build);
    Some(applied)
}

/// The proxy DLLs next to the program that may load native first: none for a store launcher
/// or anything in the designated Steam environment (Steam, its helpers and the games it
/// starts: a DLL dropped there must never load into Steam's session), else the facts' list
/// (none for a staged program: `facts_in`).
fn proxies_for(
    rt: &crate::runtime::Runtime,
    env: &str,
    r: &Resolved,
    facts: Option<&ExeFacts>,
) -> Vec<String> {
    proxies_at(rt.home(), env, r, facts)
}

fn proxies_at(home: &Path, env: &str, r: &Resolved, facts: Option<&ExeFacts>) -> Vec<String> {
    let launcher = r.launcher.as_ref().is_some_and(|f| f.value);
    let steam_env = crate::steamlogin::designated(home).is_some_and(|d| d == env);
    if launcher || steam_env {
        return vec![];
    }
    facts.map(|f| f.proxies.clone()).unwrap_or_default()
}

/// Carry an applied profile's DLL choices into the run options.
pub fn set_options(applied: Option<&Applied>, opts: &mut crate::runtime::RunOptions) {
    if let Some(p) = applied {
        opts.dll_overrides = p.dlls.clone();
        opts.launcher = p.launcher;
        opts.upscale = p.upscale;
        opts.upscale_scale = p.upscale_scale;
        opts.perfmode = p.perfmode;
        opts.present_filter = p.present_filter;
        opts.d3d_a8 = p.d3d_a8;
        opts.vk_features = p.vk_features;
        opts.vk_layer_off = p.vk_layer_off;
        opts.math_safe = p.math_safe;
        opts.dwm_off = p.dwm_off;
        opts.placement_work = p.placement_work;
        opts.screen_dpi = p.screen_dpi;
        opts.desktop_scale = p.desktop_scale;
    }
}

/// The runtime plan of a launch (§3.3): the profile's runtimes and the runtimes whose DLLs the
/// import check finds missing (or missing exports of, for Wine's builtin VC++ DLLs), as
/// (installable catalogue ids in order, ids this build cannot install with why).
pub fn runtime_plan(profile_runtimes: &[String], check: &Value) -> (Vec<&'static str>, Vec<Value>) {
    runtime_plan_with(
        profile_runtimes,
        check,
        &[],
        crate::layers::extra_runtimes_enabled(),
    )
}

/// The redistributables installer intel says program `exe` of environment `env` needs (A3's need
/// ids), only with `VMMATE_INSTALLER_INTEL=1`; none for an installer, an unreadable file or a path
/// through a link.
pub fn intel_needs(rt: &crate::runtime::Runtime, env: &str, exe: &str) -> Vec<String> {
    if !vmmate_compatdb::intel::enabled() {
        return vec![];
    }
    let Ok(meta) = rt.meta(env) else {
        return vec![];
    };
    read_intel_needs(&meta.dir, exe)
}

/// Read the redistributables installer intel says program `exe` in `dir` needs (ignoring
/// `VMMATE_INSTALLER_INTEL`), cached per file version; none for an installer, an unreadable file
/// or a path through a link.
fn read_intel_needs(dir: &Path, exe: &str) -> Vec<String> {
    let Ok(host) = crate::engine::dos_to_host(dir, exe) else {
        return vec![];
    };
    // opened by a walk that follows no link in any folder, then only that descriptor is used:
    // its metadata for the cache key, its bytes for intel
    let Ok(f) = crate::guestfs::open_file(dir, &host) else {
        return vec![];
    };
    // read once per file version (size, ctime, inode): a launch does not re-read up to 24 MiB
    // (ctime: a guest can set a file's mtime back after changing it, never its ctime)
    use std::os::unix::fs::MetadataExt as _;
    type Key = (std::path::PathBuf, u64, (i64, i64), u64);
    static CACHE: std::sync::Mutex<Vec<(Key, Vec<String>)>> = std::sync::Mutex::new(Vec::new());
    let Ok(m) = f.metadata() else {
        return vec![];
    };
    let key = (host.clone(), m.len(), (m.ctime(), m.ctime_nsec()), m.ino());
    let lock = || CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((_, v)) = lock().iter().find(|(k, _)| *k == key) {
        return v.clone();
    }
    // read without the cache's lock: another launch's read never waits for this one
    let needs: Vec<String> = match vmmate_compatdb::installer_intel_opened(&host, f) {
        Ok(i) if i.installer.is_none() => i.needs.into_iter().map(|n| n.id).collect(),
        _ => vec![],
    };
    let mut cache = lock();
    if cache.len() >= 64 {
        cache.remove(0);
    }
    cache.push((key, needs.clone()));
    needs
}

/// [`runtime_plan`] with the program's installer-intel needs (`needs`: [`intel_needs`]) and the
/// extra runtimes offered or not (`extra`: `VMMATE_RUNTIMES_EXTRA=1`). A need is acted on only
/// where the import check cannot see it ([`crate::fetch::route_need`]: XNA 4.0); the others wait
/// for the import check to find their DLL missing (builtins and the app's own copies first).
pub fn runtime_plan_with(
    profile_runtimes: &[String],
    check: &Value,
    needs: &[String],
    extra: bool,
) -> (Vec<&'static str>, Vec<Value>) {
    runtime_plan_with_mono(
        profile_runtimes,
        check,
        needs,
        extra,
        crate::monort::packed().is_some(),
    )
}

fn runtime_plan_with_mono(
    profile_runtimes: &[String],
    check: &Value,
    needs: &[String],
    extra: bool,
    has_mono: bool,
) -> (Vec<&'static str>, Vec<Value>) {
    let mut want: Vec<&'static str> = vec![];
    let mut unavailable: Vec<Value> = vec![];
    let note = |id: &str, why: String, unavailable: &mut Vec<Value>| {
        if !unavailable.iter().any(|u| u["runtime"] == id) {
            unavailable.push(json!({"runtime": id, "why": why}));
        }
    };
    for r in profile_runtimes {
        match crate::fetch::dependency_in(r, extra) {
            Some(d) if !want.contains(&d.pin.id) => want.push(d.pin.id),
            Some(_) => {}
            None => note(
                r,
                "named by the profile; not installable by this build".into(),
                &mut unavailable,
            ),
        }
    }
    let machine = check["machine"].as_str().unwrap_or("");
    for g in check["gaps"].as_array().into_iter().flatten() {
        let kind = g["kind"].as_str().unwrap_or("");
        let subject = g["subject"].as_str().unwrap_or("");
        let dll = match kind {
            "missing_dll" | "missing_delay_dll" => subject,
            // Wine's builtin msvcp140 lacks a newer export: the real runtime has it
            "missing_import" => subject.split('!').next().unwrap_or(""),
            _ => continue,
        };
        // an export our XInput or XAudio2 lacks is no reason to ask: Wine's copy loads first even
        // with Microsoft's installed. Only D3DX and the shader compiler are native-first.
        let dll_lower = dll.to_ascii_lowercase();
        if kind == "missing_import"
            && !dll_lower.starts_with("d3dx")
            && !dll_lower.starts_with("d3dcompiler_")
            && vmmate_compatdb::redist_for_dll(dll_lower.trim_end_matches(".dll"))
                == Some(crate::fetch::DIRECTX_JUN2010.pin.id)
        {
            continue;
        }
        if let Some(id) = crate::fetch::runtime_for_dll_in(dll, machine, extra) {
            if !want.contains(&id) {
                want.push(id);
            }
        } else if kind != "missing_import"
            && let Some(id) = crate::fetch::runtime_unavailable(dll)
        {
            let why = if extra {
                format!("{dll} is missing; this build has no approved installer for it")
            } else {
                format!("{dll} is missing; off (VMMATE_RUNTIMES_EXTRA=1 turns it on)")
            };
            note(id, why, &mut unavailable);
        }
    }
    for n in needs {
        match crate::fetch::route_need_in(n, extra, has_mono) {
            crate::fetch::NeedRoute::Install(id) => {
                if !want.contains(&id) {
                    want.push(id);
                }
            }
            crate::fetch::NeedRoute::ImportCheck(_) => {}
            crate::fetch::NeedRoute::Unavailable(why) => note(n, why, &mut unavailable),
        }
    }
    (want, unavailable)
}

/// Shared runtime plan feeding both [`explain`] (`runtimes_pending`) and [`prepare_runtimes`].
/// Adds what [`directx_search`] finds when profiles are on, the scan is not skipped (store client or Steam
/// `applaunch`), `directx-jun2010-x64` is not already planned, and `directx-jun2010-x64` is not
/// already installed in `drive_c`. If it finds x64 while `directx-jun2010` is already
/// planned, replaces it by `directx-jun2010-x64` (one install, one question).
/// The last value: that search ran out of time, so the plan may lack DirectX.
fn full_runtime_plan(
    rt: &crate::runtime::Runtime,
    env: &str,
    dir: &Path,
    exe: &str,
    profile_runtimes: &[String],
    skip_directx_scan: bool,
) -> (Vec<&'static str>, Vec<Value>, bool) {
    full_runtime_plan_in(
        rt,
        env,
        dir,
        exe,
        profile_runtimes,
        skip_directx_scan,
        crate::monort::packed().is_some(),
    )
}

fn full_runtime_plan_in(
    rt: &crate::runtime::Runtime,
    env: &str,
    dir: &Path,
    exe: &str,
    profile_runtimes: &[String],
    skip_directx_scan: bool,
    has_mono: bool,
) -> (Vec<&'static str>, Vec<Value>, bool) {
    let check = rt.check_imports(env, exe).unwrap_or(Value::Null);
    let mut needs = intel_needs(rt, env, exe);
    let microsofts = has_mono && crate::monort::microsofts_own(dir);
    let mono_owed = has_mono && !microsofts && !crate::monort::installed(dir);
    if mono_owed
        && !needs.iter().any(|n| n == "dotnetfx")
        && read_intel_needs(dir, exe).iter().any(|n| n == "dotnetfx")
    {
        needs.push("dotnetfx".into());
    }
    let mono_failed = mono_owed
        && needs.iter().any(|n| n == "dotnetfx")
        && crate::baserefresh::gave_up(
            rt.home(),
            &crate::monort::env_key(env),
            crate::monort::SHA256,
        );
    if microsofts || mono_failed {
        needs.retain(|n| n != "dotnetfx");
    }
    let (mut want, mut unavailable) = runtime_plan_with_mono(
        profile_runtimes,
        &check,
        &needs,
        crate::layers::extra_runtimes_enabled(),
        has_mono,
    );
    if mono_failed {
        let d = &crate::fetch::WINE_MONO.pin;
        unavailable.push(json!({"runtime": d.id, "app": d.app,
            "why": "its install failed three times in this environment"}));
    }
    let mut incomplete = false;
    let drive_c = dir.join("drive_c");
    let dx32 = crate::fetch::DIRECTX_JUN2010.pin.id;
    let dx64 = crate::fetch::DIRECTX_JUN2010_X64.pin.id;
    if profiles_enabled()
        && !skip_directx_scan
        && !want.contains(&dx64)
        && crate::fetch::DIRECTX_JUN2010_X64
            .installed_at(&drive_c)
            .is_none()
    {
        match directx_search(dir, exe) {
            Ok(Some(id)) if id == dx64 => {
                if let Some(slot) = want.iter_mut().find(|x| **x == dx32) {
                    *slot = dx64;
                } else {
                    want.push(dx64);
                }
            }
            Ok(Some(id)) => {
                if !want.contains(&id) {
                    want.push(id);
                }
            }
            Ok(None) => {}
            Err(DirectxTimeout) => incomplete = true,
        }
    }
    (want, unavailable, incomplete)
}

/// Run the runtime plan before a launch: each planned runtime that is not in the environment
/// yet is installed (`install`: `Runtime::install_dependency`, which snapshots first and rolls
/// back a failed install). While `busy`, nothing is installed: missing runtimes are listed
/// instead, and those already consented (or needing no consent) add an `after_quit` line. A
/// failure is reported and the launch goes on (the import gaps say what is still missing).
/// `None`: nothing to do or report.
pub fn prepare_runtimes(
    rt: &crate::runtime::Runtime,
    env: &str,
    exe: &str,
    profile_runtimes: &[String],
    launcher: bool,
    busy: bool,
    install: &dyn Fn(&str) -> Result<Value>,
) -> Option<Value> {
    let dir = rt.meta(env).ok()?.dir;
    let skip_directx_scan = launcher || crate::appdefaults::applaunch(&dir, exe).is_some();
    let (want, unavailable, _) =
        full_runtime_plan(rt, env, &dir, exe, profile_runtimes, skip_directx_scan);
    if want.is_empty() && unavailable.is_empty() {
        return None;
    }
    let drive_c = dir.join("drive_c");
    let (mut installed, mut failed, mut present, mut missing) = (vec![], vec![], vec![], vec![]);
    let mut after_quit = vec![];
    for id in want {
        let Some(d) = crate::fetch::dependency(id) else {
            continue;
        };
        if d.installed_at(&drive_c).is_some() {
            present.push(id);
            continue;
        }
        if let Some(why) = d.refused_in(&drive_c) {
            missing.push(json!({"runtime": id, "app": d.pin.app, "why": why}));
            continue;
        }
        if vmmate_store::consent::of_dependency(id)
            == Some(vmmate_store::consent::Component::DirectX)
            && pending_runtime_consent(rt.home(), env, exe, id) == Some("not-now")
        {
            missing.push(json!({
                "runtime": id,
                "app": d.pin.app,
                "why": "the person chose Not Now for this game",
            }));
            continue;
        }
        if busy {
            missing.push(json!({"runtime": id, "app": d.pin.app,
                "why": "the environment is running; installed only while it is stopped"}));
            // Only promise components the person agreed to (or that need no consent).
            if matches!(
                pending_runtime_consent(rt.home(), env, exe, id),
                None | Some("agreed")
            ) && !after_quit.contains(&d.pin.app)
            {
                after_quit.push(d.pin.app);
            }
            continue;
        }
        match install(id) {
            Ok(v) => installed.push(json!({"runtime": id, "app": d.pin.app, "result": v})),
            Err(e) => failed.push(json!({
                "runtime": id,
                "app": d.pin.app,
                "kind": e.kind(),
                "error": e.to_string(),
            })),
        }
    }
    let mut notices = vec![];
    if !installed.is_empty() {
        let now = crate::run::now_ms();
        // the licences are already recorded under their installers (accept_runtime_licence);
        // here the app's own entry learns them too. A failed write is logged, never dropped
        if let Err(e) = update_record(rt.home(), env, |rec, _| {
            let e = rec.exes.entry(exe_key(exe)).or_default();
            for i in &installed {
                if let Some(id) = i["runtime"].as_str()
                    && !e.runtimes_installed.iter().any(|r| r == id)
                {
                    e.runtimes_installed.push(id.to_string());
                }
                if let Some(l) = RuntimeLicence::from_install(&i["result"], now) {
                    push_licence(e, l);
                }
            }
        }) {
            eprintln!(
                "vmmate: environment {env}: {exe}'s record of its installed runtimes was not written: {e}"
            );
        }
        notices.extend(
            installed
                .iter()
                .filter_map(|i| i["result"]["notice"].as_str().map(str::to_string)),
        );
    }
    let mut v = json!({});
    for (k, x) in [
        ("installed", installed),
        ("failed", failed),
        ("missing", missing),
        ("unavailable", unavailable),
    ] {
        if !x.is_empty() {
            v[k] = Value::Array(x);
        }
    }
    if !present.is_empty() {
        v["present"] = json!(present);
    }
    // one line each for the app to show (the licence a silent install accepted)
    if !notices.is_empty() {
        v["notices"] = json!(notices);
    }
    if !after_quit.is_empty() {
        v["after_quit"] = json!(format!(
            "VMMate installs {} only while the app is closed. Quit the app completely, then open it again.",
            after_quit.join(", ")
        ));
    }
    Some(v)
}

/// Before a launcher's launch (§3.6): the per-game DLL choices of every title profile's exe in
/// the launcher's library (bounded scan), written as AppDefaults while the environment is
/// stopped. Each game's resolved D3D11 renderer becomes `d3d11`/`dxgi` load orders there,
/// because the launcher's own `WINEDLLOVERRIDES` no longer carries them to its children.
/// `d3d12`: the caller holds our d3d12.dll in place for this launcher's launch
/// ([`crate::runtime::Runtime::d3d12_children_hold`], VMMATE_STEAM_CHILD_D3D12): games whose
/// Direct3D 12 is vmmate's keep it, and `d3d12_games` counts those given a native d3d12.
pub fn launcher_children(
    rt: &crate::runtime::Runtime,
    env: &str,
    exe: &str,
    d3d12: bool,
) -> Option<Value> {
    let meta = rt.meta(env).ok()?;
    let host = crate::engine::dos_to_host(&meta.dir, exe).ok()?;
    crate::env::no_symlinks_in_parents(&meta.dir, &host).ok()?;
    let db = crate::mcp::compat_db(rt.home());
    let build = engine_build(rt.engine_install_root());
    let rec = load_record(rt.home(), env);
    // `steamapps` itself may be a link a program made: never list host folders
    let roots: Vec<PathBuf> = crate::appdefaults::library_roots(&host)
        .into_iter()
        .filter(|root| crate::env::no_symlinks_in_parents(&meta.dir, root).is_ok())
        .collect();
    let system = std::cell::OnceCell::new();
    let ok = |n: &str| {
        default_child_ok(
            n,
            system
                .get_or_init(|| crate::steamlogin::system_program_names(&meta.dir))
                .as_ref(),
        )
    };
    let scan = child_choices(
        &roots,
        &db,
        build,
        &rec,
        steam_child_d3d_enabled().then_some(CHILD_CAPS),
        &ok,
        &mut |name, r, facts| game_dlls(rt, env, &meta.dir, name, r, facts, d3d12).0,
    );
    let mut v = write_appdefaults(rt, env, &meta.dir, &scan.choices);
    v["games"] = json!(scan.games);
    if d3d12 {
        v["d3d12_games"] = json!(native_d3d12_games(&scan.choices));
    }
    if scan.defaults > 0 {
        v["default_games"] = json!(scan.defaults);
    }
    if !scan.conflicts.is_empty() {
        v["conflicts"] = json!(scan.conflicts);
    }
    Some(v)
}

/// `VMMATE_STEAM_CHILD_D3D=1` (default off): a launcher's games without a profile
/// or a local choice get the Direct3D load orders a direct launch would give them as
/// AppDefaults too ([`child_choices`]), so a Steam-started game takes vmmate's d3d9/d3d8/ddraw
/// instead of Wine's builtins.
pub fn steam_child_d3d_enabled() -> bool {
    vmmate_brand::var_os("VMMATE_STEAM_CHILD_D3D").is_some_and(|v| v == "1")
}

/// `VMMATE_STEAM_CHILD_D3D12=1` (default off): a launcher's games whose Direct3D 12
/// would be vmmate's keep it, with vmmate's Direct3D 11 and DXGI, instead of Wine's
/// ([`crate::runtime::launcher_child_opts`]); the launcher keeps our d3d12.dll in place for its
/// run and each game's vmmate-d3d reads its own AppDefaults `d3d12` load order.
pub fn steam_child_d3d12_enabled() -> bool {
    vmmate_brand::var_os("VMMATE_STEAM_CHILD_D3D12").is_some_and(|v| v == "1")
}

/// Whether a launch takes the d3d12 hold for its games (`switch`: VMMATE_STEAM_CHILD_D3D12): a
/// launcher that is steam.exe and runs with d3d12 none itself; a launch naming its own d3d12
/// gets no hold, so its claim can never undo the games' native d3d12.
pub fn children_d3d12_hold_wanted(
    switch: bool,
    launcher: bool,
    exe: &str,
    d3d12: crate::runtime::D3d12,
) -> bool {
    switch && launcher && exe_key(exe) == "steam.exe" && d3d12 == crate::runtime::D3d12::None
}

/// The programs in `choices` whose AppDefaults load d3d12 native first: the games a launcher
/// keeps our d3d12.dll for.
fn native_d3d12_games(choices: &crate::appdefaults::Choices) -> usize {
    choices
        .values()
        .filter(|dlls| {
            dlls.iter()
                .any(|(d, m)| d == "d3d12" && m.trim_start().starts_with(['n', 'N']))
        })
        .count()
}

/// Whether `profile_explain` may count on the d3d12 AppDefaults of environment `env` for a
/// Steam-started game: the switch is on, and either Steam runs from a launch
/// that kept our d3d12.dll, or nothing runs and the environment could keep it at Steam's next
/// launch. A live launch without it (switch off then, or nothing chose d3d12) never counts.
fn children_d3d12(rt: &crate::runtime::Runtime, env: &str, dir: &Path) -> bool {
    steam_child_d3d12_enabled()
        && rt
            .live_children_d3d12(env)
            .unwrap_or_else(|| rt.d3d12_children_ready(env, dir))
}

/// Bounds of the defaults' scan ([`child_choices`]).
#[derive(Clone, Copy, Debug)]
struct ChildCaps {
    /// Most unnamed programs looked at (taken round-robin over the game folders).
    programs: usize,
    /// Most bytes of unnamed programs read for facts, when the DB needs the file
    /// ([`vmmate_compatdb::Db::title_needs_file`]); each read counts up to `facts::HASH_MAX`.
    bytes: u64,
    /// Most AppDefaults keys (`appdefaults::MAX_EXES`).
    keys: usize,
}

const CHILD_CAPS: ChildCaps = ChildCaps {
    programs: 512,
    bytes: 512 << 20,
    keys: crate::appdefaults::MAX_EXES,
};

/// Lower-case name starts of programs games ship beside them that are not the game: runtime
/// installers, setups, uninstallers, crash reporters and generic launchers. AppDefaults are
/// keyed by name for the whole prefix, so such names get no default choices.
const NOT_GAME_PREFIXES: &[&str] = &[
    "vcredist",
    "vc_redist",
    "dxsetup",
    "dxwebsetup",
    "dotnetfx",
    "ndp4",
    "oalinst",
    "physx",
    "setup",
    "install",
    "unins",
    "uninstall",
    "ue4prereq",
    "ueprereq",
    "crashreport",
    "unitycrashhandler",
    "launcher",
    "launch.exe",
    "start.exe",
    "game.exe",
];

/// Whether `name` (lower case) may get the defaults: a plain name none of Steam's, vmmate's,
/// the prefix's system programs (`system`: `None` when the listing failed, then none may)
/// or [`NOT_GAME_PREFIXES`].
fn default_child_ok(name: &str, system: Option<&std::collections::HashSet<String>>) -> bool {
    crate::appdefaults::writable_exe(name)
        && !NOT_GAME_PREFIXES.iter().any(|p| name.starts_with(p))
        && !crate::steamlogin::not_a_game(name)
        && system.is_some_and(|s| !s.contains(name))
}

/// A program's AppDefaults load orders from its name, resolution and facts ([`game_dlls`]).
type DllsFor<'a> = dyn FnMut(&str, &Resolved, Option<&ExeFacts>) -> Vec<(String, String)> + 'a;

/// What [`child_choices`] found in a launcher's library.
#[derive(Debug, Default)]
struct ChildScan {
    choices: crate::appdefaults::Choices,
    conflicts: Vec<String>,
    /// Programs with a profile or a local choice.
    games: usize,
    /// Programs without either that got the defaults (`defaults` on).
    defaults: usize,
}

/// The AppDefaults choices for the programs below `roots` (a launcher's library): each one
/// with a profile or a local choice gets `dlls_for` of its resolution, launcher profiles
/// excepted. With `defaults` (VMMATE_STEAM_CHILD_D3D, its caps), every other program name `ok` allows
/// gets `dlls_for` of its empty resolution without facts (no proxy DLLs: the Direct3D load
/// orders a direct launch gives it), after all of the first kind: a profile or a local choice
/// for the same name wins, and the defaults never push one out of the key cap.
///
/// Unnamed programs are taken round-robin over the game folders up to `caps.programs`. Their
/// files are read for facts only when the DB has a title profile without an exe name that
/// matches on the file (product, version, sha256), within `caps.bytes`; a program past the
/// budget gets nothing (a profile it might match still wins). Otherwise only its folder is
/// looked at (store ids, engine family), and the facts cache is not touched.
fn child_choices(
    roots: &[PathBuf],
    db: &vmmate_compatdb::Db,
    build: u64,
    rec: &LocalRecord,
    defaults: Option<ChildCaps>,
    ok: &dyn Fn(&str) -> bool,
    dlls_for: &mut DllsFor<'_>,
) -> ChildScan {
    use crate::appdefaults as ad;
    use std::collections::{BTreeMap, HashSet};
    let caps = defaults.unwrap_or(ChildCaps {
        programs: 0,
        bytes: 0,
        keys: 0,
    });
    let defaults = defaults.is_some();
    // the DB's exe names and the ones the person (or an agent) set choices for
    let names: HashSet<&str> = db
        .profile_exe_names()
        .chain(rec.exes.keys().map(String::as_str))
        .collect();
    let mut scan = ChildScan::default();
    let mut plain: BTreeMap<String, Resolved> = BTreeMap::new();
    let mut profiled = HashSet::new();
    // unnamed programs by game folder (root index, first component below it)
    let mut folders: BTreeMap<(usize, String), Vec<PathBuf>> = BTreeMap::new();
    let mut take = |name: String, r: Resolved, facts: Option<&ExeFacts>, scan: &mut ChildScan| {
        if r.launcher.as_ref().is_some_and(|f| f.value) {
            return;
        }
        if !r.sets_anything() {
            if defaults && ok(&name) {
                plain.entry(name).or_insert(r);
            }
            return;
        }
        scan.games += 1;
        profiled.insert(name.clone());
        let dlls = dlls_for(&name, &r, facts);
        ad::add(&mut scan.choices, &mut scan.conflicts, &name, dlls);
    };
    for (i, root) in roots.iter().enumerate() {
        for game in ad::scan(root, &|n| defaults || names.contains(n)) {
            let Some(name) = game.file_name().map(|n| n.to_string_lossy().to_lowercase()) else {
                continue;
            };
            if names.contains(name.as_str()) {
                let facts = vmmate_compatdb::facts::cached(&game);
                let r = resolve(db, &name, facts.as_deref(), build, rec);
                take(name, r, facts.as_deref(), &mut scan);
            } else if ok(&name) {
                let folder = game
                    .strip_prefix(root)
                    .ok()
                    .and_then(|p| p.components().next())
                    .map(|c| c.as_os_str().to_string_lossy().into_owned())
                    .unwrap_or_default();
                folders.entry((i, folder)).or_default().push(game);
            }
        }
    }
    let needs_file = db.title_needs_file();
    let mut budget = caps.bytes;
    let mut looked = 0usize;
    let mut round = 0usize;
    while looked < caps.programs {
        let mut any = false;
        for game in folders.values().filter_map(|v| v.get(round)) {
            any = true;
            if looked >= caps.programs {
                break;
            }
            let name = game
                .file_name()
                .map(|n| n.to_string_lossy().to_lowercase())
                .unwrap_or_default();
            looked += 1;
            let facts = if needs_file {
                let size = std::fs::symlink_metadata(game).map_or(u64::MAX, |m| m.len());
                let cost = size.min(vmmate_compatdb::facts::HASH_MAX);
                if cost > budget {
                    continue;
                }
                budget -= cost;
                vmmate_compatdb::facts::cached(game)
            } else {
                vmmate_compatdb::facts::without_file(game).map(std::sync::Arc::new)
            };
            let r = resolve(db, &name, facts.as_deref(), build, rec);
            take(name, r, facts.as_deref(), &mut scan);
        }
        if !any {
            break;
        }
        round += 1;
    }
    drop(take);
    for (name, r) in plain {
        if scan.choices.len() >= caps.keys || profiled.contains(&name) {
            continue;
        }
        let dlls = dlls_for(&name, &r, None);
        let before = scan.choices.len();
        ad::add(&mut scan.choices, &mut scan.conflicts, &name, dlls);
        scan.defaults += usize::from(scan.choices.len() > before);
    }
    scan
}

/// `VMMATE_PROFILES=0`: the AppDefaults values an earlier launcher launch wrote are removed
/// (while the environment is stopped; else at a later launch), so the switch restores today's
/// behaviour for the games too. `None` when there were none.
pub fn clear_appdefaults(rt: &crate::runtime::Runtime, env: &str) -> Option<Value> {
    let dir = rt.meta(env).ok()?.dir;
    if !crate::appdefaults::any_written(&appdefaults_state(rt.home(), env).ok()?) {
        return None;
    }
    let none = crate::appdefaults::Choices::new();
    Some(write_appdefaults(rt, env, &dir, &none))
}

/// Write `choices` as the environment's AppDefaults under the record lock, with the environment
/// held still. An idle warm session is ended first only when the write changes something.
fn write_appdefaults(
    rt: &crate::runtime::Runtime,
    env: &str,
    dir: &Path,
    choices: &crate::appdefaults::Choices,
) -> Value {
    use crate::appdefaults as ad;
    let done = appdefaults_state(rt.home(), env).and_then(|state| {
        let change = !ad::unchanged(dir, &state, choices);
        rt.with_env_still(env, change, |busy| {
            with_record_lock(rt.home(), env, || ad::write(dir, &state, choices, busy))
        })
    });
    match done {
        Ok(Ok(Ok(v))) => v,
        Ok(Ok(Err(e)) | Err(e)) | Err(e) => {
            json!({"appdefaults": "failed", "error": e.to_string()})
        }
    }
}

/// The DLL load orders AppDefaults carry for a game a launcher starts: its profile's rules
/// (and mod-loader proxies), then the Direct3D paths a direct launch would give it (the
/// profile's and today's defaults: vmmate d3d8/ddraw, VMMATE_D3D_DEFAULT). `d3d12`: the
/// launcher keeps our d3d12.dll for its games ([`children_d3d12`]).
fn game_dlls(
    rt: &crate::runtime::Runtime,
    env: &str,
    env_dir: &Path,
    name: &str,
    r: &Resolved,
    facts: Option<&ExeFacts>,
    d3d12: bool,
) -> (Vec<(String, String)>, bool) {
    let proxies = proxies_for(rt, env, r, facts);
    let p = apply(r, &json!({}), &proxies);
    let mut dlls: Vec<(String, String)> = p
        .dlls
        .iter()
        .map(|(n, m)| (n.clone(), (*m).to_string()))
        .collect();
    let mut call = p.call.clone();
    call["exe"] = json!(name);
    let mut direct = false;
    if let Ok(opts) = crate::mcp::run_options(&call, false) {
        let (opts, d) = crate::runtime::launcher_child_opts(opts, d3d12);
        direct = d;
        for (n, m) in crate::runtime::d3d_dll_orders(env_dir, &opts) {
            if !dlls.iter().any(|(d, _)| *d == n) {
                dlls.push((n, m));
            }
        }
    }
    (dlls, direct)
}

fn pending_runtime_consent(
    home: &Path,
    env: &str,
    exe: &str,
    dep_id: &str,
) -> Option<&'static str> {
    let c = vmmate_store::consent::of_dependency(dep_id)?;
    if !c.offered() {
        return Some("not-offered");
    }
    if c == vmmate_store::consent::Component::DirectX {
        if vmmate_store::consent::agreed(home, c) {
            return Some("agreed");
        }
        let key = vmmate_store::gamefile::key(env, exe);
        return Some(if vmmate_store::dxgames::not_now(home).contains(&key) {
            "not-now"
        } else {
            "needed"
        });
    }
    Some(match vmmate_store::consent::answer(home, c) {
        Some(vmmate_store::consent::Answer::Agreed) => "agreed",
        Some(vmmate_store::consent::Answer::NotNow) => "not-now",
        None => "needed",
    })
}

/// `profile_explain {env, exe}`: the resolution a launch would apply, read-only.
pub fn explain(rt: &crate::runtime::Runtime, env: &str, exe: &str) -> Result<Value> {
    let meta = rt.meta(env)?;
    let facts = facts_in(&meta.dir, exe);
    let db = crate::mcp::compat_db(rt.home());
    let (mut v, applied, r) = explain_at(
        rt.home(),
        rt.engine_install_root(),
        &db,
        facts.as_deref(),
        env,
        exe,
    );
    v["database"] = json!({"version": db.version, "profiles": db.profiles.len(), "skipped_profiles": db.skipped_profiles.len()});
    let applaunch = if profiles_enabled() {
        crate::appdefaults::applaunch(&meta.dir, exe)
    } else {
        None
    };
    // the runtimes the next launch needs first (its profile's and what the import check finds
    // missing, not in the environment yet): the menu-bar app asks the launch to install them
    // and says "Installing Microsoft Visual C++ runtime…" while it runs
    if profiles_enabled() {
        let drive_c = meta.dir.join("drive_c");
        let (want, unavailable, incomplete) = full_runtime_plan(
            rt,
            env,
            &meta.dir,
            exe,
            &applied.runtimes,
            applied.launcher || applaunch.is_some(),
        );
        let pending: Vec<Value> = want
            .into_iter()
            .filter_map(crate::fetch::dependency)
            .filter(|d| d.installed_at(&drive_c).is_none())
            .map(|d| {
                // the size is what a person waits to download; Wine Mono comes with VMMate
                let bytes = d
                    .pin
                    .size
                    .filter(|_| d.pin.id != crate::fetch::WINE_MONO.pin.id);
                let mut row = json!({"runtime": d.pin.id, "app": d.pin.app, "bytes": bytes});
                if let Some(state) = pending_runtime_consent(rt.home(), env, exe, d.pin.id) {
                    row["consent"] = json!(state);
                }
                row
            })
            .collect();
        if !pending.is_empty() {
            v["runtimes_pending"] = json!(pending);
        }
        if !unavailable.is_empty() {
            v["runtimes_unavailable"] = json!(unavailable);
        }
        if incomplete {
            v["runtimes_incomplete"] = json!(true);
        }
    }
    // A Steam game opens through Steam (apps open) only when that loses nothing: profiles on,
    // its fields ones AppDefaults carry (the others: d3d12, d3d_ec, args, switches... reach
    // only a direct launch), and its choices already in user.reg (written at Steam's last
    // launch while the environment was stopped; a deferred write applies nothing).
    let carried = v["fields"].as_object().is_none_or(|f| {
        f.keys()
            .all(|k| matches!(k.as_str(), "dll" | "d3d11" | "mod_loaders"))
    });
    if carried && let Some((steam, appid)) = applaunch {
        let name = exe_key(exe);
        let d3d12 = children_d3d12(rt, env, &meta.dir);
        let (dlls, direct) = game_dlls(rt, env, &meta.dir, &name, &r, facts.as_deref(), d3d12);
        if !direct
            && appdefaults_state(rt.home(), env)
                .is_ok_and(|st| crate::appdefaults::in_place(&meta.dir, &st, &name, dlls))
        {
            v["steam_applaunch"] = json!({"steam": steam, "appid": appid});
        }
    }
    if rt.windows_update_due(env) {
        v["windows_update"] = json!(true);
    }
    let mut call = if profiles_enabled() {
        applied.call.clone()
    } else {
        json!({})
    };
    if let Some(o) = call.as_object_mut() {
        o.insert("exe".into(), json!(exe));
    }
    let mut opts = crate::mcp::run_options(&call, false).unwrap_or_default();
    if profiles_enabled() {
        set_options(Some(&applied), &mut opts);
    }
    let our_d3d = rt.uses_our_d3d(&meta.dir, &opts);
    let upscale_off = rt.launch_upscale_off(&opts);
    let store_client = opts.launcher || v.get("steam_applaunch").is_some();
    if rt.dlss_offer_for(env, &meta.dir, exe, our_d3d, upscale_off, store_client) {
        v["dlss_offer"] = json!(true);
    }
    Ok(v)
}

/// What [`explain`] and diagnostics share: the resolved profile and how it came to be, read from
/// the data folder and the engine's install root only.
fn explain_at(
    home: &Path,
    install_root: &Path,
    db: &vmmate_compatdb::Db,
    facts: Option<&ExeFacts>,
    env: &str,
    exe: &str,
) -> (Value, Applied, Resolved) {
    let build = engine_build(install_root);
    let rec = load_record(home, env);
    let r = resolve(db, exe, facts, build, &rec);
    let proxies = proxies_at(home, env, &r, facts);
    let applied = apply(&r, &json!({}), &proxies);
    let mut v = applied.profile.clone();
    v["env"] = json!(env);
    v["exe"] = json!(exe);
    v["engine_build"] = json!(build);
    v["enabled"] = json!(profiles_enabled());
    v["facts"] = match facts {
        Some(f) => serde_json::to_value(f).unwrap_or(Value::Null),
        None => json!(null),
    };
    if let Some(e) = rec.exes.get(&exe_key(exe))
        && *e != ExeRecord::default()
    {
        v["local"] = serde_json::to_value(e).unwrap_or(Value::Null);
    }
    (v, applied, r)
}

/// `profile_explain` for Collect Diagnostics, which has no [`crate::runtime::Runtime`]: read-only,
/// no launch-only parts (pending runtimes, the Steam launch).
pub fn explain_for_diag(
    home: &Path,
    install_root: &Path,
    env_dir: &Path,
    env: &str,
    exe: &str,
) -> Value {
    let facts = facts_in(env_dir, exe);
    let db = crate::mcp::compat_db(home);
    explain_at(home, install_root, &db, facts.as_deref(), env, exe).0
}

/// `profile_set {env, exe, overrides}`: write (or clear) the program's local overrides. An
/// agent only in environments it created (the `network_set` rule).
pub fn set(
    rt: &crate::runtime::Runtime,
    env: &str,
    exe: &str,
    overrides: Option<&Value>,
) -> Result<Value> {
    let meta = rt.meta(env)?;
    if rt.serves_agent() && !meta.agent_created {
        return Err(Error::PolicyViolation(
            "an agent sets profile overrides only in environments it created; this one is the person's".into(),
        ));
    }
    let settings = parse_overrides(overrides)?;
    let key = exe_key(exe);
    if key.is_empty() || key.len() > 128 || key.contains(['\0', ':']) {
        return Err(Error::InvalidArgument(format!("exe {exe:?}")));
    }
    update_record(rt.home(), env, |rec, kept| {
        // the new settings replace an entry this build could not read (it is not kept)
        kept.remove(&key);
        let entry = rec.exes.entry(key.clone()).or_default();
        entry.settings = settings;
        if *entry == ExeRecord::default() {
            rec.exes.remove(&key);
        }
    })?;
    let mut v = explain(rt, env, exe)?;
    v["saved"] = json!(true);
    Ok(v)
}

#[cfg(test)]
mod tests;

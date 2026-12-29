//! On-screen presentation of a headless environment (`present` tool): the native presenter
//! (`vmmate-present`, outside the sandbox) shows each winemagic frame as a real Mac window,
//! and the environment's input pump (`helper.exe NUL input`, inside the sandbox) replays
//! what the person does there with SendInput. The pump's stdin *is* the presenter's stdout:
//! the controller connects them and never sees the input (a person may type a password).
//!
//! This is how Chromium/CEF apps (Steam, Electron apps, launchers) become visible on the Mac:
//! their GPU process draws into the browser process's window, which winemagic composites
//! across processes and winemac does not.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::{Mutex, OnceLock};

use crate::error::{Error, Result};

/// The presenter binary: `vmmate-present` next to this executable. Debug builds
/// also honour `VMMATE_PRESENT` and the build's target dirs; a release (shipped) controller never
/// takes the presenter from the environment or from outside its own folder, with one
/// exception: a release controller in a cargo target dir (`target/release`, next to cargo's
/// `CACHEDIR.TAG`) takes `VMMATE_PRESENT` when it names that checkout's test-hooks build
/// (`target/hooks/release/vmmate-present`, check.sh "build present test-hooks"), which the e2e
/// and lane drivers point it at (e2e d3d9-draw-desktop, steam-overlay-test.py). A shipped
/// controller has no CACHEDIR.TAG above it, and the variable can name no other file.
pub fn presenter_exe() -> Result<PathBuf> {
    let exe = std::env::current_exe().map_err(|e| Error::io("current exe", e))?;
    // Through a `vmmate` symlink (the app bundle's, or one on PATH): look next to the binary.
    let exe = std::fs::canonicalize(&exe).unwrap_or(exe);
    let dir = exe.parent().map(Path::to_path_buf).unwrap_or_default();
    presenter_exe_with(
        cfg!(debug_assertions),
        std::env::var_os("VMMATE_PRESENT"),
        &dir,
    )
}

fn presenter_exe_with(dev: bool, env: Option<std::ffi::OsString>, dir: &Path) -> Result<PathBuf> {
    if let Some(p) = env {
        if dev {
            return Ok(PathBuf::from(p));
        }
        match checkout_hooks_presenter(dir, Path::new(&p)) {
            Some(h) => return Ok(h),
            // once per controller: every presented launch asks
            None => {
                static NOTED: std::sync::Once = std::sync::Once::new();
                NOTED.call_once(|| {
                    eprintln!(
                        "vmmate: VMMATE_PRESENT ignored: a release controller takes only its checkout's test-hooks presenter (target/hooks/release/vmmate-present)"
                    )
                });
            }
        }
    }
    let mut c = vec![dir.join("vmmate-present")];
    if dev {
        c.push(dir.join("../release/vmmate-present"));
        c.push(dir.join("../aarch64-apple-darwin/release/vmmate-present"));
    }
    c.into_iter().find(|p| p.is_file()).ok_or_else(|| {
        Error::InvalidArgument(
            "present needs vmmate-present next to the controller (cargo build -p vmmate-present --release)"
                .into(),
        )
    })
}

/// `want` when it is the test-hooks presenter of the cargo target dir the controller (in `dir`)
/// was built in: `dir` is `<target>/release` with cargo's `<target>/CACHEDIR.TAG`, and `want`
/// resolves (links followed) to the regular file `<target>/hooks/release/vmmate-present`.
fn checkout_hooks_presenter(dir: &Path, want: &Path) -> Option<PathBuf> {
    if dir.file_name()? != "release" {
        return None;
    }
    let target = dir.parent()?;
    if !std::fs::symlink_metadata(target.join("CACHEDIR.TAG")).is_ok_and(|m| m.is_file()) {
        return None;
    }
    let hooks = std::fs::canonicalize(target.join("hooks/release/vmmate-present")).ok()?;
    let want = std::fs::canonicalize(want).ok()?;
    (want == hooks && std::fs::metadata(&hooks).is_ok_and(|m| m.is_file())).then_some(hooks)
}

/// A presented environment's presenter (the controller's own program) and input pump (a
/// confined engine process).
pub(crate) struct Presented {
    pub presenter: Child,
    pub pump: crate::policy::Confined,
}

/// Presenter and pump of each presented environment, so stop/destroy end them.
fn running() -> &'static Mutex<HashMap<String, Presented>> {
    static R: OnceLock<Mutex<HashMap<String, Presented>>> = OnceLock::new();
    R.get_or_init(|| Mutex::new(HashMap::new()))
}

pub(crate) fn register(id: &str, children: Presented) {
    if let Ok(mut m) = running().lock()
        && let Some(old) = m.insert(id.to_string(), children)
    {
        end(old);
    }
}

/// The pid of environment `id`'s presenter while it runs (started by this controller): its
/// windows are the environment's macOS windows (`windows host:true`, fix-r14).
pub(crate) fn presenter_pid(id: &str) -> Option<i32> {
    let mut m = running().lock().ok()?;
    let p = &mut m.get_mut(id)?.presenter;
    // (an exit status read here stays in the Child for quit_requests)
    if p.try_wait().ok()?.is_some() {
        return None;
    }
    i32::try_from(p.id()).ok()
}

/// End the environment's presenter and pump (if this controller started them).
pub(crate) fn stop(id: &str) {
    let gone = running().lock().ok().and_then(|mut m| m.remove(id));
    if let Some(c) = gone {
        end(c);
    }
    if let Ok(mut p) = plans().lock() {
        p.remove(id);
    }
}

/// How a presented launch shows its environment (display "desktop" as the presenter): the
/// program's name for the Dock and menu bar, and the screen it was sized for.
#[derive(Debug, Clone, PartialEq)]
pub struct Plan {
    pub name: String,
    pub geometry: Geometry,
    /// The program's Windows path (its icon for the Dock, [`icon_file`]).
    pub exe: String,
}

fn plans() -> &'static Mutex<HashMap<String, Plan>> {
    static P: OnceLock<Mutex<HashMap<String, Plan>>> = OnceLock::new();
    P.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Remember the plan of environment `id`'s presented launch (a later `present` call uses it).
pub(crate) fn set_plan(id: &str, plan: Plan) {
    if let Ok(mut p) = plans().lock() {
        p.insert(id.to_string(), plan);
    }
}

/// The plan of environment `id`'s presented launch, if it has one.
pub(crate) fn plan(id: &str) -> Option<Plan> {
    plans().lock().ok()?.get(id).cloned()
}

/// Stop the presenter of `id` if one runs; whether one did (`steam_login`: the person's input
/// must not interleave with the login's keys).
pub(crate) fn stop_if_running(id: &str) -> bool {
    let gone = running().lock().ok().and_then(|mut m| m.remove(id));
    let had = gone.is_some();
    if let Some(c) = gone {
        end(c);
    }
    had
}

/// The presenter's exit status after the person forced Quit on an app that ignored the first
/// (vmmate-present `force_quit`): its pump already ended the app's window processes, and the
/// controller stops the environment.
pub(crate) const QUIT_EXIT: i32 = 75;

fn quits() -> &'static Mutex<std::collections::BTreeSet<String>> {
    static Q: OnceLock<Mutex<std::collections::BTreeSet<String>>> = OnceLock::new();
    Q.get_or_init(|| Mutex::new(std::collections::BTreeSet::new()))
}

/// Environments to stop because the person force-quit their app: presenters that exited with
/// [`QUIT_EXIT`] since the last look (their presenter and pump are ended here) and those not
/// stopped yet. Each stays until [`quit_done`].
pub(crate) fn quit_requests() -> Vec<String> {
    if let Ok(mut m) = running().lock() {
        let exited: Vec<String> = m
            .iter_mut()
            .filter_map(|(id, kids)| {
                kids.presenter
                    .try_wait()
                    .ok()
                    .flatten()
                    .is_some_and(|st| st.code() == Some(QUIT_EXIT))
                    .then(|| id.clone())
            })
            .collect();
        for id in &exited {
            if let Some(c) = m.remove(id) {
                end(c);
            }
        }
        if let Ok(mut q) = quits().lock() {
            q.extend(exited);
        }
    }
    quits()
        .lock()
        .map(|q| q.iter().cloned().collect())
        .unwrap_or_default()
}

/// Environment `id`'s forced quit was handled (stopped, destroyed or gone).
pub(crate) fn quit_done(id: &str) {
    if let Ok(mut q) = quits().lock() {
        q.remove(id);
    }
}

fn end(mut p: Presented) {
    let _ = p.presenter.kill();
    let _ = p.presenter.wait();
    let _ = p.pump.kill();
    let _ = p.pump.wait();
}

// ---------------- the presenter as display "desktop" (docs/designs/present-desktop.md) ----------------

/// Whether display "desktop" means winemagic plus the presenter (the default) rather than
/// Wine's winemac.drv: `VMMATE_DESKTOP_DISPLAY=winemac` switches back (the fallback until parity is
/// proven); an engine without winemagic, or no presenter build, keeps winemac.
pub(crate) fn presented_desktop() -> bool {
    std::env::var("VMMATE_DESKTOP_DISPLAY").map_or(true, |v| v != "winemac")
}

/// Whether display "desktop" of an environment with `clipboard` granted is presented. The
/// presenter has no Mac clipboard yet (present-desktop.md G7) and winemagic none at all, so an
/// environment the person granted the clipboard keeps winemac, whose clipboard holds the grant's
/// direction (engine patch 0151), until G7 lands; `VMMATE_DESKTOP_CLIPBOARD_WINEMAC=0` presents
/// it anyway (no Mac clipboard).
pub(crate) fn presented_desktop_with(clipboard: crate::grants::Clipboard) -> bool {
    presented_for(
        presented_desktop(),
        vmmate_brand::var_os("VMMATE_DESKTOP_CLIPBOARD_WINEMAC").as_deref(),
        clipboard,
    )
}

fn presented_for(
    presented: bool,
    keep_winemac: Option<&std::ffi::OsStr>,
    clipboard: crate::grants::Clipboard,
) -> bool {
    presented
        && (clipboard == crate::grants::Clipboard::Off || keep_winemac.is_some_and(|v| v == "0"))
}

/// The Mac's main screen as a presented environment's Windows screen: its size in pixels at
/// `scale` pixels per point, the matching DPI and the work area (less the menu bar and Dock).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Geometry {
    /// Windows pixels per Mac point (the screen's backing scale; 1 with `VMMATE_RETINA=0`).
    pub scale: f64,
    pub width: u32,
    pub height: u32,
    pub dpi: u32,
    /// left, top, right, bottom (Windows screen pixels)
    pub work: [i32; 4],
    /// The screen's top refresh rate (NSScreen.maximumFramesPerSecond), 0 if the presenter
    /// did not say (an older one, or macOS before 12).
    pub hz: u32,
    /// HDR1: the screen's potential EDR headroom
    /// (NSScreen.maximumPotentialExtendedDynamicRangeColorComponentValue), 0 if the presenter did
    /// not say or said something outside 1..=64.
    pub edr: f32,
}

impl Geometry {
    /// From the presenter's `--screen` line: {"w","h","scale","visible":[x,top,w,h]} (points),
    /// and "hz" (the top refresh rate) from presenters that report it.
    pub(crate) fn parse(line: &str, retina: bool) -> Option<Geometry> {
        let v: serde_json::Value = serde_json::from_str(line.trim()).ok()?;
        let (w, h) = (v["w"].as_f64()?, v["h"].as_f64()?);
        let backing = v["scale"].as_f64().unwrap_or(1.0);
        let scale = if retina && backing >= 1.5 {
            backing.round().clamp(1.0, 3.0)
        } else {
            1.0
        };
        let vis: Vec<f64> = v["visible"]
            .as_array()?
            .iter()
            .filter_map(serde_json::Value::as_f64)
            .collect();
        if !(320.0..=8192.0).contains(&w) || !(240.0..=8192.0).contains(&h) || vis.len() != 4 {
            return None;
        }
        // the Windows screen is at most 7680x4320 (vmmate-display's screen_size clamps)
        let scale = if w * scale > 7680.0 || h * scale > 4320.0 {
            1.0
        } else {
            scale
        };
        let px = |p: f64| (p * scale).round() as i32;
        let (width, height) = (px(w) as u32, px(h) as u32);
        let mut work = [
            px(vis[0]),
            px(vis[1]),
            px(vis[0] + vis[2]),
            px(vis[1] + vis[3]),
        ];
        work[0] = work[0].clamp(0, width as i32);
        work[1] = work[1].clamp(0, height as i32);
        work[2] = work[2].clamp(work[0], width as i32);
        work[3] = work[3].clamp(work[1], height as i32);
        let hz = v["hz"]
            .as_u64()
            .filter(|hz| (24..=240).contains(hz))
            .map_or(0, |hz| hz as u32);
        let edr = v["edr"]
            .as_f64()
            .filter(|e| e.is_finite() && (1.0..=64.0).contains(e))
            .map_or(0.0, |e| e as f32);
        Some(Geometry {
            scale,
            width,
            height,
            dpi: (96.0 * scale).round() as u32,
            work,
            hz,
            edr,
        })
    }

    /// `VMMATE_SCREEN`'s value: `<w>x<h>`, plus `@<hz>` with VMMATE_VSYNC real (VS1, the default) when the
    /// presenter reported the screen's rate, so win32u's modes, the DXGI mode list and both
    /// pacers start at the real display's rate.
    fn screen_spec(&self, vsync_real: bool) -> String {
        if vsync_real && self.hz != 0 {
            format!("{}x{}@{}", self.width, self.height, self.hz)
        } else {
            format!("{}x{}", self.width, self.height)
        }
    }

    /// The same screen at one Windows pixel per Mac point, 96 DPI (`VMMATE_DESKTOP_SCALE=point`,
    /// runtime.rs `point_desktop`): non-Retina 1:1 point scaling, the same as `VMMATE_RETINA=0`
    /// gives every launch. A game that takes the desktop size renders 1710x1107
    /// on a 13" Air instead of 3420x2214, a quarter of the pixels; the presenter (`--scale 1`)
    /// shows each Windows pixel on one point. A screen already at one pixel per point is unchanged.
    pub(crate) fn points(self) -> Geometry {
        if self.scale <= 1.0 {
            return self;
        }
        let s = self.scale;
        let down = |v: i32| (f64::from(v) / s).round() as i32;
        let width = (f64::from(self.width) / s).round() as u32;
        let height = (f64::from(self.height) / s).round() as u32;
        let mut work = self.work.map(down);
        work[0] = work[0].clamp(0, width as i32);
        work[1] = work[1].clamp(0, height as i32);
        work[2] = work[2].clamp(work[0], width as i32);
        work[3] = work[3].clamp(work[1], height as i32);
        Geometry {
            scale: 1.0,
            width,
            height,
            dpi: 96,
            work,
            ..self
        }
    }

    /// With `on`, the screen keeps its pixel size but reports 96 DPI, so Wine does not
    /// virtualise DPI-unaware windows into a half-size screen: a game asking for 1920x1080 gets
    /// 1920x1080 pixels (shown at 960x540 points)
    /// instead of a window clamped to the screen's size in points (Heaven: 1716x1080 on a
    /// 1710-point screen). Text is half size, so runtime.rs `retina_pixel_dpi` decides per launch.
    pub(crate) fn pixel_dpi(self, on: bool) -> Geometry {
        Geometry {
            dpi: if on { 96 } else { self.dpi },
            ..self
        }
    }

    /// The engine environment of a presented launch: the screen, its DPI and work area, and
    /// Mac title bars for windows with a caption (winemagic's `presented`).
    pub(crate) fn apply(&self, cmd: &mut crate::engine::EngineCmd) {
        const VARS: [&str; 4] = [
            "VMMATE_SCREEN",
            "VMMATE_SCREEN_DPI",
            "VMMATE_SCREEN_WORK",
            "VMMATE_PRESENTED",
        ];
        cmd.env.retain(|(k, _)| !VARS.contains(&k.as_str()));
        let w = self.work;
        let real =
            vmmate_gpucmd::vsync::Mode::of(vmmate_brand::var("VMMATE_VSYNC").ok().as_deref())
                .real();
        cmd.env
            .push((VARS[0].into(), self.screen_spec(real).into()));
        cmd.env.push((VARS[1].into(), self.dpi.to_string().into()));
        cmd.env.push((
            VARS[2].into(),
            format!("{},{},{},{}", w[0], w[1], w[2], w[3]).into(),
        ));
        cmd.env.push((VARS[3].into(), "1".into()));
    }
}

/// The main screen's geometry, asked of the presenter (`--screen`, AppKit; no window, no
/// privacy prompt), kept for five minutes.
pub(crate) fn screen_geometry(presenter: &Path) -> Option<Geometry> {
    type Cached = Option<(std::time::Instant, Geometry)>;
    static CACHE: OnceLock<Mutex<Cached>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(None));
    if let Ok(c) = cache.lock()
        && let Some((t, g)) = *c
        && t.elapsed() < std::time::Duration::from_secs(300)
    {
        return Some(g);
    }
    // not disclaimed (it would carry vmmate's privacy grants): only our own signed presenter
    crate::helpersig::verify(presenter, crate::helpersig::Helper::Presenter).ok()?;
    #[allow(
        clippy::disallowed_methods,
        reason = "VMMate's own native presenter asked for the screen size; reads nothing of an environment"
    )]
    let out = std::process::Command::new(presenter)
        .arg("--screen")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let retina = std::env::var("VMMATE_RETINA").map_or(true, |v| v != "0");
    let g = Geometry::parse(&String::from_utf8_lossy(&out.stdout), retina)?;
    if let Ok(mut c) = cache.lock() {
        *c = Some((std::time::Instant::now(), g));
    }
    Some(g)
}

/// The name the Dock and the menu bar show for a program: its file name without `.exe`,
/// capitalized when it is all lower case ("steam.exe" -> "Steam", "VSCodium.exe" -> "VSCodium");
/// letters, digits, spaces and `-_.()+` only, at most 48 characters.
pub(crate) fn app_name(exe: &str) -> String {
    let file = exe.rsplit(['\\', '/']).next().unwrap_or(exe);
    let stem = file
        .strip_suffix(".exe")
        .or_else(|| file.strip_suffix(".EXE"))
        .unwrap_or(file);
    let clean: String = stem
        .chars()
        .filter(|c| c.is_alphanumeric() || " -_.()+".contains(*c))
        .take(48)
        .collect();
    let clean = clean.trim().trim_matches('.').to_string();
    if clean.is_empty() {
        return "Windows app".into();
    }
    let clean = if clean.chars().all(|c| !c.is_uppercase()) {
        let mut cs = clean.chars();
        match cs.next() {
            Some(f) => f.to_uppercase().chain(cs).collect(),
            None => clean,
        }
    } else {
        clean
    };
    // a Windows program must not pass for one of the Mac's own apps in the Dock or Cmd-Tab
    if looks_like_mac_app(&clean) {
        return format!("{clean} (Windows)");
    }
    clean
}

/// Mac apps a Windows program's name must not imitate (compared after `fold`).
const MAC_APPS: &[&str] = &[
    "finder",
    "safari",
    "systemsettings",
    "systempreferences",
    "keychainaccess",
    "passwords",
    "terminal",
    "mail",
    "messages",
    "appstore",
    "activitymonitor",
    "dock",
    "facetime",
    "photos",
    "notes",
    "calendar",
    "contacts",
    "music",
    "preview",
    "textedit",
    "siri",
    "spotlight",
    "screentime",
    "softwareupdate",
    "installer",
    "vmmate",
];

fn looks_like_mac_app(name: &str) -> bool {
    MAC_APPS.contains(&fold(name).as_str())
}

/// A name reduced for comparison: lower case, letters and digits only, the Cyrillic and Greek
/// letters that look like Latin ones (and 0/1 for o/l) folded to them.
fn fold(name: &str) -> String {
    name.chars()
        .flat_map(char::to_lowercase)
        .filter(|c| c.is_alphanumeric())
        .map(|c| match c {
            'а' | 'α' => 'a',
            'с' | 'ϲ' => 'c',
            'е' | 'ε' => 'e',
            'һ' => 'h',
            'і' | 'ι' | 'ı' | '1' | 'ӏ' => 'l',
            'ј' => 'j',
            'к' | 'κ' => 'k',
            'м' => 'm',
            'о' | 'ο' | '0' => 'o',
            'р' | 'ρ' => 'p',
            'ѕ' => 's',
            'т' | 'τ' => 't',
            'у' | 'γ' => 'y',
            'х' | 'χ' => 'x',
            'ԁ' => 'd',
            'ν' => 'v',
            'ԝ' | 'ω' => 'w',
            'п' => 'n',
            c => c,
        })
        .collect()
}

/// The renderer of a guest program's Dock icon: its `.ico` (every size) to an `.icns` with the
/// program's icon on vmmate's tile at every size (vmmate-dockicon, docs/designs/dock-names.md).
pub(crate) trait DockIcons {
    fn icns(&self, ico: &[u8]) -> Option<Vec<u8>>;
    /// What tells this renderer's files apart in the cache (the light and dark variants).
    fn variant(&self) -> &'static str {
        ""
    }
}

/// Bump when the renderer's output changes: the cached icons are made again. 2: full tiles,
/// BI_BITFIELDS and 16 bpp images, dark variants.
pub(crate) const ICON_CACHE_VERSION: u32 = 2;
/// Largest icon file made or reused (the presenter reads at most 8 MiB too).
pub(crate) const ICON_FILE_MAX: u64 = 8 << 20;
/// Icons kept in `<home>/icons` (the least recently made go).
const ICONS_KEPT: usize = 64;

/// The presenter's `--icon` file for a program whose icon is `ico`: `<home>/icons/<hash>.icns`,
/// made once per icon (hash of the icon bytes and [`ICON_CACHE_VERSION`]) and reused by every
/// launch of it. Written beside its place and renamed in (a reader never sees half a file);
/// `<home>/icons` is refused when it is not a real directory (a link). None: no icon to show.
pub(crate) fn icon_file(home: &Path, ico: &[u8], r: &dyn DockIcons) -> Option<PathBuf> {
    use std::io::Write as _;
    use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
    if ico.is_empty() {
        return None;
    }
    let dir = home.join("icons");
    match std::fs::symlink_metadata(&dir) {
        Ok(m) if m.is_dir() => {}
        Ok(_) => return None,
        Err(_) => {
            std::fs::DirBuilder::new().mode(0o700).create(&dir).ok()?;
            if !std::fs::symlink_metadata(&dir).is_ok_and(|m| m.is_dir()) {
                return None;
            }
        }
    }
    let mut keyed = ICON_CACHE_VERSION.to_le_bytes().to_vec();
    keyed.extend_from_slice(r.variant().as_bytes());
    keyed.push(0);
    keyed.extend_from_slice(ico);
    let key = &crate::util::sha256_hex(&keyed)[..32];
    let suffix = match r.variant() {
        "" => String::new(),
        v => format!("-{v}"),
    };
    let path = dir.join(format!("{key}{suffix}.icns"));
    if std::fs::symlink_metadata(&path).is_ok_and(|m| m.is_file() && m.len() <= ICON_FILE_MAX) {
        return Some(path);
    }
    let bytes = r.icns(ico)?;
    if bytes.is_empty() || bytes.len() as u64 > ICON_FILE_MAX {
        return None;
    }
    // unique per process and call: two launches of one program may make its icon at once
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = dir.join(format!(".{key}.{}.{n}.tmp", std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    let written = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&tmp)
        .and_then(|mut f| f.write_all(&bytes));
    if written.is_err() || std::fs::rename(&tmp, &path).is_err() {
        let _ = std::fs::remove_file(&tmp);
        return None;
    }
    prune_icons(&dir, &path, &suffix);
    Some(path)
}

/// Keep at most [`ICONS_KEPT`] icons of one variant (`suffix`: "", "-dark", "-art" or "-artdark"), each variant
/// counted on its own (oldest first out; never `keep`).
fn prune_icons(dir: &Path, keep: &Path, suffix: &str) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    let mut icons: Vec<(std::time::SystemTime, PathBuf)> = rd
        .flatten()
        .filter_map(|e| {
            let p = e.path();
            let m = std::fs::symlink_metadata(&p).ok()?;
            let stem = p.file_stem()?.to_str()?;
            let ours = match suffix {
                "" => !stem.contains('-'),
                s => stem.ends_with(s),
            };
            (m.is_file() && p.extension().is_some_and(|x| x == "icns") && ours && p != keep)
                .then(|| (m.modified().unwrap_or(std::time::UNIX_EPOCH), p))
        })
        .collect();
    if icons.len() < ICONS_KEPT {
        return;
    }
    icons.sort();
    for (_, p) in icons.iter().take(icons.len() + 1 - ICONS_KEPT) {
        let _ = std::fs::remove_file(p);
    }
}

/// The presenter's Dock icon arguments for a program whose icon is `ico` (None: none known
/// yet). Icon v2 off (`v2` false): `--icon` only. On: `--icon` and `--icon-dark`; with no
/// usable icon `--monogram` (the name's initial), plus `later` (light, dark): files the
/// controller fills in after the launch when the program's MUI or a shortcut names an icon
/// ([`spawn_later_icon`]; `--icon-later`, `--icon-dark-later`).
pub(crate) fn icon_args(
    home: &Path,
    ico: Option<&[u8]>,
    v2: bool,
    later: Option<&(PathBuf, PathBuf)>,
    light: &dyn DockIcons,
    dark: &dyn DockIcons,
) -> Vec<std::ffi::OsString> {
    let mut out: Vec<std::ffi::OsString> = Vec::new();
    if let Some(l) = ico.and_then(|i| icon_file(home, i, light)) {
        out.extend(["--icon".into(), l.into_os_string()]);
        if v2 && let Some(d) = ico.and_then(|i| icon_file(home, i, dark)) {
            out.extend(["--icon-dark".into(), d.into_os_string()]);
        }
        return out;
    }
    if !v2 {
        return out;
    }
    out.push("--monogram".into());
    if let Some((l, d)) = later {
        out.extend([
            "--icon-later".into(),
            l.clone().into_os_string(),
            "--icon-dark-later".into(),
            d.clone().into_os_string(),
        ]);
    }
    out
}

/// Where environment `env`'s later icon goes: `<home>/present/<env>/icon-later.icns` and
/// `icon-later-dark.icns` (the folder [`forget_bundle`] removes). None for an id that is not
/// plain alphanumerics.
pub(crate) fn later_paths(home: &Path, env: &str) -> Option<(PathBuf, PathBuf)> {
    if env.is_empty() || !env.chars().all(|c| c.is_ascii_alphanumeric()) {
        return None;
    }
    let dir = home.join("present").join(env);
    Some((
        dir.join("icon-later.icns"),
        dir.join("icon-later-dark.icns"),
    ))
}

/// After a launch, off its path: look for the program's icon in its MUI and the shortcuts
/// that open it ([`crate::apps::fallback_ico`], a folder walk), and when one renders, put its
/// light and dark `.icns` at `later` (dark first, then light: the presenter waits for the
/// light one), each written beside its place and renamed in, never through a link.
pub(crate) fn spawn_later_icon(
    home: PathBuf,
    env_dir: PathBuf,
    exe: String,
    later: (PathBuf, PathBuf),
    art: bool,
) {
    let _ = std::thread::Builder::new()
        .name("later-icon".into())
        .spawn(move || {
            let Some(ico) = crate::apps::fallback_ico(&env_dir, &exe) else {
                return;
            };
            let (Some(l), Some(d)) = (
                icon_file(&home, &ico, &ProgramIcns { dark: false, art }),
                icon_file(&home, &ico, &ProgramIcns { dark: true, art }),
            ) else {
                return;
            };
            for (from, to) in [(d, &later.1), (l, &later.0)] {
                if put_later(&from, to).is_none() {
                    return;
                }
            }
        });
}

/// Copy the cached icon `from` to `to` (a new file renamed into place; its folder made 0700
/// when missing and refused when it is a link).
fn put_later(from: &Path, to: &Path) -> Option<()> {
    use std::io::Write as _;
    use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
    let dir = to.parent()?;
    if std::fs::symlink_metadata(dir).is_err() {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .ok()?;
    }
    if !std::fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir()) {
        return None;
    }
    let bytes = std::fs::read(from).ok()?;
    let tmp = dir.join(format!(".later.{}.tmp", std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    let ok = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&tmp)
        .and_then(|mut f| f.write_all(&bytes))
        .is_ok();
    if !ok || std::fs::rename(&tmp, to).is_err() {
        let _ = std::fs::remove_file(&tmp);
        return None;
    }
    Some(())
}

/// Remove environment `env`'s presenter bundle (`bundle`), if any: at env_destroy.
pub(crate) fn forget_bundle(home: &Path, env: &str) {
    if env.is_empty() || !env.chars().all(|c| c.is_ascii_alphanumeric()) {
        return;
    }
    let dir = home.join("present").join(env);
    if std::fs::symlink_metadata(&dir).is_ok_and(|m| m.is_dir()) {
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// Whether a presented program gets its own `<name>.app` around a copy of the presenter (its
/// name in the Dock and Cmd-Tab). Not when the presenter lies inside an app bundle (the shipped
/// `vmmate.app/Contents/MacOS/vmmate-present`): that binary is signed as part of the notarized
/// app, its signature binds no Info.plist and no resources, so inside a hand-made bundle it is
/// broken code (errSecCSResourcesNotSealed, -67056) and Gatekeeper's launch scan of a downloaded
/// vmmate's process tree showed a "can't be opened" dialog for every presented program
/// (release-v1e rc10 QA, syspolicyd "Prompt shown (1, 0)" for com.vmmate.present.<env>). The
/// shipped app presents with the presenter where it is, inside the approved app (the Dock then
/// says vmmate). Dev builds (target/release) keep the named bundles.
pub(crate) fn needs_own_bundle(presenter: &Path) -> bool {
    let p = std::fs::canonicalize(presenter).unwrap_or_else(|_| presenter.to_path_buf());
    let macos = p.parent();
    let contents = macos.and_then(Path::parent);
    let app = contents.and_then(Path::parent);
    let in_app = macos
        .and_then(Path::file_name)
        .is_some_and(|n| n == "MacOS")
        && contents
            .and_then(Path::file_name)
            .is_some_and(|n| n == "Contents")
        && app
            .and_then(Path::extension)
            .is_some_and(|e| e.eq_ignore_ascii_case("app"));
    !in_app
}

/// The presenter as an app of its own for the Dock and Cmd-Tab:
/// `<home>/present/<env>/<name>.app`, an Info.plist naming it and a copy (an APFS clone) of the
/// presenter as its executable, remade when the presenter changes. In the controller's own
/// directory, never the environment's (a guest must not be able to replace a program that
/// runs outside its sandbox). With `game` (Game Mode on for the launch, the controller's
/// `VMMATE_GAMEMODE`) its Info.plist carries the games category, as `wine-game.app`'s does: the
/// presenter owns the window that enters a fullscreen Space, and macOS gives Game Mode to the app
/// whose window that is (gm1 lab, GM1-P0). Returns the executable to start.
pub(crate) fn bundle(
    home: &Path,
    env: &str,
    name: &str,
    presenter: &Path,
    game: bool,
) -> Result<PathBuf> {
    use std::os::unix::fs::MetadataExt;
    let safe_env: String = env
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .take(64)
        .collect();
    if safe_env.is_empty() || safe_env.len() != env.len() {
        return Err(Error::InvalidArgument(format!("environment id {env:?}")));
    }
    let name = app_name(name);
    let dir = home.join("present").join(&safe_env);
    let app = dir.join(format!("{name}.app"));
    let exe = app.join("Contents/MacOS/vmmate-present");
    let src = std::fs::metadata(presenter).map_err(|e| Error::io_path("stat", presenter, e))?;
    let stamp = format!(
        "{} {} {}{}",
        src.len(),
        src.mtime(),
        src.mtime_nsec(),
        if game { " game" } else { "" }
    );
    let stamp_path = app.join("Contents/stamp");
    if std::fs::read_to_string(&stamp_path).is_ok_and(|s| s == stamp) && exe.is_file() {
        return Ok(exe);
    }
    // a fresh bundle (the names of this environment's earlier programs go)
    if std::fs::symlink_metadata(&dir).is_ok() {
        std::fs::remove_dir_all(&dir).map_err(|e| Error::io_path("remove", &dir, e))?;
    }
    let macos = app.join("Contents/MacOS");
    std::fs::create_dir_all(&macos).map_err(|e| Error::io_path("create", &macos, e))?;
    let game_keys = if game {
        format!(
            "\t<key>LSApplicationCategoryType</key><string>{}</string>\n\t<key>LSSupportsGameMode</key><true/>\n",
            vmmate_gamemode::GAMES_CATEGORY
        )
    } else {
        String::new()
    };
    let plist = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>CFBundleExecutable</key><string>vmmate-present</string>
	<key>CFBundleIdentifier</key><string>com.vmmate.present.{safe_env}</string>
	<key>CFBundleName</key><string>{name}</string>
	<key>CFBundleDisplayName</key><string>{name}</string>
	<key>CFBundlePackageType</key><string>APPL</string>
	<key>CFBundleShortVersionString</key><string>1.0</string>
	<key>CFBundleVersion</key><string>1</string>
	<key>NSHighResolutionCapable</key><true/>
	<key>NSSupportsAutomaticGraphicsSwitching</key><true/>
{game_keys}</dict>
</plist>
"#
    );
    let info = app.join("Contents/Info.plist");
    std::fs::write(&info, plist).map_err(|e| Error::io_path("write", &info, e))?;
    // Bytes only (crate::util::copy_program), never std::fs::copy: that clones on APFS and keeps
    // the presenter's com.apple.quarantine, and this bundle lies outside the app the person
    // approved, so macOS showed a second "downloaded from the internet" dialog for it on the first
    // run of a downloaded vmmate.
    crate::util::copy_program(presenter, &exe).map_err(|e| Error::io_path("copy", &exe, e))?;
    std::fs::write(&stamp_path, stamp).map_err(|e| Error::io_path("write", &stamp_path, e))?;
    Ok(exe)
}

/// A program's icon images (every size of its `.ico`), from an `.ico`'s bytes, decoded by the
/// bounded decoder ([`crate::apps::icon`]).
pub fn icon_images(ico: &[u8]) -> Vec<vmmate_dockicon::Image> {
    crate::apps::icon::decode_ico_all_within(ico, &mut crate::apps::icon::Budget::default())
        .into_iter()
        .filter_map(|r| vmmate_dockicon::Image::from_rgba(r.w, r.h, r.px))
        .collect()
}

/// The `.icns` the Dock shows for a guest program: its icon on vmmate's tile, every size
/// ([`vmmate_dockicon::icns`]). None when it has no icon.
pub fn program_icns(ico: &[u8]) -> Option<Vec<u8>> {
    vmmate_dockicon::icns(&icon_images(ico), vmmate_dockicon::Tile::Auto)
}

/// [`program_icns`] for the Dock's dark appearance ([`vmmate_dockicon::auto_dark_tile`]).
pub fn program_icns_dark(ico: &[u8]) -> Option<Vec<u8>> {
    let imgs = icon_images(ico);
    vmmate_dockicon::icns(&imgs, vmmate_dockicon::auto_dark_tile(&imgs))
}

/// [`program_icns`] (or, `dark`, [`program_icns_dark`]) as the presenter's icon renderer.
pub(crate) struct ProgramIcns {
    pub dark: bool,
    /// Art mode ([`dock_art`]): [`vmmate_dockicon::icns_art`], cached apart.
    pub art: bool,
}

impl DockIcons for ProgramIcns {
    fn variant(&self) -> &'static str {
        match (self.art, self.dark) {
            (false, false) => "",
            (false, true) => "dark",
            (true, false) => "art",
            (true, true) => "artdark",
        }
    }

    fn icns(&self, ico: &[u8]) -> Option<Vec<u8>> {
        if self.art {
            return vmmate_dockicon::icns_art(&icon_images(ico), self.dark);
        }
        if self.dark {
            return program_icns_dark(ico);
        }
        program_icns(ico)
    }
}

/// Whether the Dock shows a program's art in art mode (on by default since
/// 2026-11-07; `VMMATE_DOCK_ART=0` is the kill switch):
/// big on a backplate of its own colours, enlarged by a method per kind of art
/// ([`vmmate_dockicon::render_art`]); the presenter gets `--dock-art` for the icons it renders
/// itself (a window's icon, the monogram).
pub(crate) fn dock_art() -> bool {
    std::env::var_os("VMMATE_DOCK_ART").is_none_or(|v| v != "0")
}

/// Whether the presenter gets icon v2 (the dark variant, the monogram, the later icon): on by
/// default since 2026-11-07, always with art mode; `VMMATE_PRESENT_ICON_V2=0`
/// with `VMMATE_DOCK_ART=0` is rc12's v1.
pub(crate) fn icon_v2(art: bool) -> bool {
    art || std::env::var_os("VMMATE_PRESENT_ICON_V2").is_none_or(|v| v != "0")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_clipboard_grant_keeps_the_desktop_on_winemac() {
        use crate::grants::Clipboard;
        use std::ffi::OsStr;
        assert!(presented_for(true, None, Clipboard::Off));
        assert!(!presented_for(true, None, Clipboard::In));
        assert!(!presented_for(true, None, Clipboard::Both));
        assert!(!presented_for(true, Some(OsStr::new("1")), Clipboard::Both));
        assert!(presented_for(true, Some(OsStr::new("0")), Clipboard::In));
        assert!(presented_for(true, Some(OsStr::new("0")), Clipboard::Both));
        assert!(!presented_for(false, Some(OsStr::new("0")), Clipboard::Off));
        assert!(!presented_for(false, None, Clipboard::Off));
    }

    #[test]
    fn geometry_from_the_screen() {
        let l = r#"{"w":1512,"h":982,"scale":2,"visible":[0,37,1512,882]}"#;
        let g = Geometry::parse(l, true).unwrap();
        assert_eq!((g.scale, g.width, g.height, g.dpi), (2.0, 3024, 1964, 192));
        assert_eq!(g.work, [0, 74, 3024, 1838]);
        let g1 = Geometry::parse(l, false).unwrap();
        assert_eq!(
            (g1.scale, g1.width, g1.height, g1.dpi),
            (1.0, 1512, 982, 96)
        );
        // a screen too large for 2x falls back to 1x
        let big = r#"{"w":5120,"h":2880,"scale":2,"visible":[0,25,5120,2855]}"#;
        assert_eq!(Geometry::parse(big, true).unwrap().scale, 1.0);
        assert!(Geometry::parse("{}", true).is_none());
        assert!(
            Geometry::parse(r#"{"w":10,"h":10,"scale":1,"visible":[0,0,10,10]}"#, true).is_none()
        );
        let mut cmd = crate::engine::EngineCmd {
            program: PathBuf::new(),
            args: vec![],
            env: vec![("VMMATE_SCREEN".into(), "1x1".into())],
        };
        g.apply(&mut cmd);
        g.apply(&mut cmd);
        let get = |k: &str| {
            cmd.env
                .iter()
                .filter(|(n, _)| n == k)
                .map(|(_, v)| v.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(get("VMMATE_SCREEN"), ["3024x1964"]);
        assert_eq!(get("VMMATE_SCREEN_DPI"), ["192"]);
        assert_eq!(get("VMMATE_SCREEN_WORK"), ["0,74,3024,1838"]);
        assert_eq!(get("VMMATE_PRESENTED"), ["1"]);
    }

    /// VMMATE_RETINA_96DPI: the Retina screen keeps its pixel size and work area at 96 DPI; off,
    /// nothing changes.
    #[test]
    fn the_96_dpi_switch_keeps_the_pixel_screen() {
        let l = r#"{"w":1710,"h":1107,"scale":2,"visible":[0,37,1710,1033]}"#;
        let g = Geometry::parse(l, true).unwrap();
        assert_eq!(g.pixel_dpi(false), g);
        let p = g.pixel_dpi(true);
        assert_eq!((p.scale, p.width, p.height, p.dpi), (2.0, 3420, 2214, 96));
        assert_eq!(p.work, g.work);
    }

    /// VMMATE_DESKTOP_SCALE=point: the Retina screen at one pixel per point is exactly what
    /// VMMATE_RETINA=0 gives (size, work area, 96 DPI, scale 1), rate and headroom kept; a screen
    /// already at one pixel per point is unchanged.
    #[test]
    fn the_point_desktop_is_the_non_retina_screen() {
        for l in [
            r#"{"w":1710,"h":1107,"scale":2,"visible":[0,37,1710,1033],"hz":120,"edr":2}"#,
            r#"{"w":1512,"h":982,"scale":2,"visible":[0,25,1512,912]}"#,
            r#"{"w":1281,"h":801,"scale":2,"visible":[3,25,1275,770]}"#,
        ] {
            let g = Geometry::parse(l, true).unwrap();
            let p = g.points();
            assert_eq!(p, Geometry::parse(l, false).unwrap(), "{l}");
            assert_eq!((p.scale, p.dpi, p.hz, p.edr), (1.0, 96, g.hz, g.edr));
            assert_eq!(p.points(), p);
            assert_eq!(p.pixel_dpi(true), p);
        }
        let g = Geometry::parse(
            r#"{"w":1710,"h":1107,"scale":2,"visible":[0,37,1710,1033]}"#,
            true,
        )
        .unwrap()
        .points();
        assert_eq!(
            (g.width, g.height, g.work),
            (1710, 1107, [0, 37, 1710, 1070])
        );
    }

    /// VS1: the presenter's "hz" (NSScreen.maximumFramesPerSecond) reaches VMMATE_SCREEN only
    /// with VMMATE_VSYNC=real; older presenters and impossible rates give none.
    #[test]
    fn screen_rate_from_the_presenter() {
        let l = r#"{"w":1512,"h":982,"scale":2,"visible":[0,37,1512,882],"hz":120}"#;
        let g = Geometry::parse(l, true).unwrap();
        assert_eq!(g.hz, 120);
        assert_eq!(g.screen_spec(true), "3024x1964@120");
        assert_eq!(g.screen_spec(false), "3024x1964");
        let old = r#"{"w":1512,"h":982,"scale":2,"visible":[0,37,1512,882]}"#;
        assert_eq!(Geometry::parse(old, true).unwrap().hz, 0);
        assert_eq!(
            Geometry::parse(old, true).unwrap().screen_spec(true),
            "3024x1964"
        );
        for bad in ["0", "1000", "360", "-60", "\"60\"", "60.5"] {
            let l =
                format!(r#"{{"w":1512,"h":982,"scale":2,"visible":[0,37,1512,882],"hz":{bad}}}"#);
            assert_eq!(Geometry::parse(&l, true).unwrap().hz, 0, "{bad}");
        }
    }

    /// HDR1: the presenter's "edr" (the screen's potential EDR headroom); older presenters and
    /// impossible values give 0.
    #[test]
    fn screen_edr_from_the_presenter() {
        let l = r#"{"w":1512,"h":982,"scale":2,"visible":[0,37,1512,882],"hz":120,"edr":2}"#;
        assert_eq!(Geometry::parse(l, true).unwrap().edr, 2.0);
        let old = r#"{"w":1512,"h":982,"scale":2,"visible":[0,37,1512,882]}"#;
        assert_eq!(Geometry::parse(old, true).unwrap().edr, 0.0);
        for bad in ["0.5", "65", "-2", "\"2\"", "null"] {
            let l =
                format!(r#"{{"w":1512,"h":982,"scale":2,"visible":[0,37,1512,882],"edr":{bad}}}"#);
            assert_eq!(Geometry::parse(&l, true).unwrap().edr, 0.0, "{bad}");
        }
    }

    /// A presenter and a pump stand-in (both plain test children).
    fn pres(presenter: std::process::Child, pump: std::process::Child) -> Presented {
        Presented {
            presenter,
            pump: crate::policy::Confined::from_child(pump),
        }
    }

    #[test]
    #[allow(
        clippy::disallowed_methods,
        reason = "test children standing in for a presenter and its pump"
    )]
    fn a_forced_quit_is_kept_until_handled() {
        let sh = |code: &str| {
            std::process::Command::new("/bin/sh")
                .args(["-c", code])
                .spawn()
                .unwrap()
        };
        register("quitA", pres(sh("exit 75"), sh("sleep 30")));
        register("quitB", pres(sh("exit 0"), sh("sleep 30")));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut got = Vec::new();
        while got.is_empty() && std::time::Instant::now() < deadline {
            got = quit_requests();
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(got.contains(&"quitA".to_string()), "{got:?}");
        assert!(!got.contains(&"quitB".to_string()));
        // kept until handled (a busy environment is tried again later), then gone
        assert!(
            quit_requests().contains(&"quitA".to_string()),
            "kept until handled"
        );
        quit_done("quitA");
        assert!(!quit_requests().contains(&"quitA".to_string()));
        stop("quitB");
    }

    /// fix-r14: `windows host:true` lists the presenter's windows by its pid while it runs.
    #[test]
    #[allow(
        clippy::disallowed_methods,
        reason = "test children standing in for a presenter and its pump"
    )]
    fn the_presenter_pid_while_it_runs() {
        assert_eq!(presenter_pid("pidNone"), None);
        let sh = |code: &str| {
            std::process::Command::new("/bin/sh")
                .args(["-c", code])
                .spawn()
                .unwrap()
        };
        let p = sh("sleep 30");
        let pid = p.id() as i32;
        register("pidA", pres(p, sh("sleep 30")));
        assert_eq!(presenter_pid("pidA"), Some(pid));
        register("pidB", pres(sh("exit 0"), sh("sleep 30")));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while presenter_pid("pidB").is_some() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert_eq!(
            presenter_pid("pidB"),
            None,
            "an ended presenter has no windows"
        );
        stop("pidA");
        stop("pidB");
        assert_eq!(presenter_pid("pidA"), None);
    }

    #[test]
    fn app_names() {
        assert_eq!(app_name(r"C:\Program Files (x86)\Steam\steam.exe"), "Steam");
        assert_eq!(
            app_name(r"C:\Program Files\VSCodium\VSCodium.exe"),
            "VSCodium"
        );
        assert_eq!(app_name("firefox.exe"), "Firefox");
        assert_eq!(app_name(r"C:\x\<evil>/..\.exe"), "Windows app");
        assert_eq!(app_name(r"C:\a\Notepad++.EXE"), "Notepad++");
        // any script: the bundle's name and the presenter's monogram take it as it is
        assert_eq!(app_name(r"C:\Program Files\WeChat\微信.exe"), "微信");
        assert_eq!(app_name(r"C:\x\Ärger & Co.exe"), "Ärger  Co");
        assert_eq!(app_name("../../x"), "X");
        // never passing for a Mac app, look-alike letters included
        assert_eq!(app_name(r"C:\x\Finder.exe"), "Finder (Windows)");
        assert_eq!(app_name("system settings.exe"), "System settings (Windows)");
        assert_eq!(app_name("Ѕаfаri.exe"), "Ѕаfаri (Windows)");
        assert_eq!(
            app_name("Keych\u{0430}in Access.exe"),
            "Keychаin Access (Windows)"
        );
        assert_eq!(app_name("T3rminal.exe"), "T3rminal");
        assert_eq!(app_name("Te1minal.exe"), "Te1minal");
        assert_eq!(app_name("Termina1.exe"), "Termina1 (Windows)");
        assert_eq!(app_name("Steam.exe"), "Steam");
    }

    /// A downloaded vmmate's presenter carries com.apple.quarantine; the bundle made from it must
    /// not, or macOS asks the person again (a second Gatekeeper dialog on the first run).
    #[test]
    fn the_bundle_never_carries_the_presenters_quarantine() {
        let d = std::env::temp_dir().join(format!("vmmate-present-qtn-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let presenter = d.join("vmmate-present");
        std::fs::write(&presenter, b"\xcf\xfa\xed\xfe presenter").unwrap();
        let c = |p: &Path| std::ffi::CString::new(p.as_os_str().as_encoded_bytes()).unwrap();
        let qtn = b"0083;6ae9e9ed;Safari;273340AB-5751-43AD-A51E-7D8D5B1E41E2";
        // SAFETY: valid C strings and buffer.
        let rc = unsafe {
            libc::setxattr(
                c(&presenter).as_ptr(),
                c"com.apple.quarantine".as_ptr(),
                qtn.as_ptr().cast(),
                qtn.len(),
                0,
                0,
            )
        };
        assert_eq!(rc, 0);
        let exe = bundle(&d.join("home"), "abc123", "Notepad.exe", &presenter, false).unwrap();
        assert_eq!(
            std::fs::read(&exe).unwrap(),
            std::fs::read(&presenter).unwrap()
        );
        let mut buf = [0u8; 128];
        // SAFETY: valid C strings and buffer.
        let n = unsafe {
            libc::getxattr(
                c(&exe).as_ptr(),
                c"com.apple.quarantine".as_ptr(),
                buf.as_mut_ptr().cast(),
                buf.len(),
                0,
                0,
            )
        };
        assert!(n < 0, "the presenter bundle is quarantined");
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&exe).unwrap().permissions().mode() & 0o777,
            0o755
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn bundles_name_the_app_and_follow_the_presenter() {
        let home = std::env::temp_dir().join(format!("vmm-present-bundle-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        let src = home.join("presenter");
        std::fs::write(&src, b"v1").unwrap();
        let exe = bundle(&home, "abc123", "Steam", &src, false).unwrap();
        assert!(exe.ends_with("present/abc123/Steam.app/Contents/MacOS/vmmate-present"));
        assert_eq!(std::fs::read(&exe).unwrap(), b"v1");
        let contents = exe.parent().unwrap().parent().unwrap();
        let plist = std::fs::read_to_string(contents.join("Info.plist")).unwrap();
        assert!(plist.contains("<string>Steam</string>"));
        assert!(plist.contains("com.vmmate.present.abc123"));
        // unchanged presenter: the same bundle; a changed one: remade, the old name gone
        assert_eq!(bundle(&home, "abc123", "Steam", &src, false).unwrap(), exe);
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(&src, b"v2 longer").unwrap();
        let exe2 = bundle(&home, "abc123", "VSCodium", &src, false).unwrap();
        assert_eq!(std::fs::read(&exe2).unwrap(), b"v2 longer");
        assert!(!home.join("present/abc123/Steam.app").exists());
        assert!(bundle(&home, "../..", "x", &src, false).is_err());
        assert!(bundle(&home, "", "x", &src, false).is_err());
        // Game Mode: the games category, remade when it turns on or off
        let plist_of = |exe: &Path| {
            std::fs::read_to_string(exe.parent().unwrap().parent().unwrap().join("Info.plist"))
                .unwrap()
        };
        assert!(!plist_of(&exe2).contains("app-category"));
        let g = bundle(&home, "abc123", "VSCodium", &src, true).unwrap();
        assert!(plist_of(&g).contains(
            "<key>LSApplicationCategoryType</key><string>public.app-category.games</string>"
        ));
        assert!(plist_of(&g).contains("<key>LSSupportsGameMode</key><true/>"));
        assert!(plist_of(&g).ends_with("</dict>\n</plist>\n"));
        let n = bundle(&home, "abc123", "VSCodium", &src, false).unwrap();
        assert!(!plist_of(&n).contains("app-category"));
        // env_destroy forgets it; odd ids touch nothing
        forget_bundle(&home, "../present");
        forget_bundle(&home, "");
        assert!(home.join("present/abc123").exists());
        forget_bundle(&home, "abc123");
        assert!(!home.join("present/abc123").exists());
        let _ = std::fs::remove_dir_all(&home);
    }
}

#[cfg(test)]
mod presenter_exe_tests {
    use super::{needs_own_bundle, presenter_exe_with};
    use std::path::Path;

    /// rc10 QA: a presenter inside an app bundle (the shipped, notarized vmmate.app) is never
    /// copied into a hand-made bundle (broken signature: a Gatekeeper dialog); a dev build's is.
    #[test]
    fn shipped_presenter_gets_no_own_bundle() {
        assert!(!needs_own_bundle(Path::new(
            "/Applications/vmmate.app/Contents/MacOS/vmmate-present"
        )));
        assert!(!needs_own_bundle(Path::new(
            "/x/Applications/VMMATE.APP/Contents/MacOS/vmmate-present"
        )));
        assert!(needs_own_bundle(Path::new(
            "/Users/x/vmmate/target/release/vmmate-present"
        )));
        assert!(needs_own_bundle(Path::new(
            "/x/Contents/MacOS/vmmate-present"
        )));
        assert!(needs_own_bundle(Path::new("/x/y.app/MacOS/vmmate-present")));
    }

    /// Only a debug build takes any presenter from VMMATE_PRESENT.
    #[test]
    fn env_override_is_debug_only() {
        let exe = std::fs::canonicalize(std::env::current_exe().unwrap()).unwrap();
        let dir = exe.parent().unwrap();
        let fake = std::ffi::OsString::from("/nonexistent/evil-present");
        assert_eq!(
            presenter_exe_with(true, Some(fake.clone()), dir).unwrap(),
            std::path::PathBuf::from("/nonexistent/evil-present")
        );
        if let Ok(p) = presenter_exe_with(false, Some(fake), dir) {
            assert_ne!(p, std::path::PathBuf::from("/nonexistent/evil-present"));
        }
        if let Ok(p) = presenter_exe_with(false, None, dir) {
            assert_eq!(
                p.parent(),
                Some(dir),
                "release: only next to the controller"
            );
        }
    }

    /// e2e d3d9-draw-desktop: a release controller in a cargo target dir takes its checkout's
    /// test-hooks presenter from VMMATE_PRESENT, nothing else (another file, a link to another
    /// file, a target dir without CACHEDIR.TAG, a controller outside `release`).
    #[test]
    fn release_takes_only_the_checkouts_hooks_presenter() {
        let root = std::fs::canonicalize(std::env::temp_dir())
            .unwrap()
            .join(format!("vmm-presenter-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let target = root.join("target");
        let rel = target.join("release");
        let hooks = target.join("hooks/release/vmmate-present");
        std::fs::create_dir_all(hooks.parent().unwrap()).unwrap();
        std::fs::create_dir_all(&rel).unwrap();
        std::fs::write(&hooks, b"HOOKS").unwrap();
        std::fs::write(rel.join("vmmate-present"), b"SHIPPED").unwrap();
        let other = root.join("evil-present");
        std::fs::write(&other, b"EVIL").unwrap();
        let pick = |dir: &std::path::Path, p: &std::path::Path| {
            presenter_exe_with(false, Some(p.as_os_str().to_owned()), dir).unwrap()
        };
        // no CACHEDIR.TAG: not a cargo target dir, the override is ignored
        assert_eq!(pick(&rel, &hooks), rel.join("vmmate-present"));
        std::fs::write(
            target.join("CACHEDIR.TAG"),
            b"Signature: 8a477f597d28d172789f06886806bc55",
        )
        .unwrap();
        assert_eq!(pick(&rel, &hooks), hooks);
        // a spelling with .. resolves to the same file
        assert_eq!(
            pick(&rel, &rel.join("../hooks/release/vmmate-present")),
            hooks
        );
        assert_eq!(pick(&rel, &other), rel.join("vmmate-present"));
        std::os::unix::fs::symlink(&other, root.join("link")).unwrap();
        assert_eq!(pick(&rel, &root.join("link")), rel.join("vmmate-present"));
        // a controller outside <target>/release (a bundle's Contents/MacOS) never takes it
        let macos = root.join("App.app/Contents/MacOS");
        std::fs::create_dir_all(&macos).unwrap();
        std::fs::write(macos.join("vmmate-present"), b"BUNDLE").unwrap();
        assert_eq!(pick(&macos, &hooks), macos.join("vmmate-present"));
        let _ = std::fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
#[path = "present_golden.rs"]
mod golden;

#[cfg(test)]
mod dock_icon_tests {
    use super::{DockIcons, ICONS_KEPT, icon_file};
    use std::cell::Cell;

    struct Counting(Cell<u32>, usize);
    impl DockIcons for Counting {
        fn icns(&self, ico: &[u8]) -> Option<Vec<u8>> {
            self.0.set(self.0.get() + 1);
            let mut v = b"icns".to_vec();
            v.extend_from_slice(ico);
            v.resize(v.len().max(self.1), 0);
            Some(v)
        }
    }

    fn home(tag: &str) -> std::path::PathBuf {
        let h = std::env::temp_dir().join(format!("vmm-dockicon-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&h);
        std::fs::create_dir_all(&h).unwrap();
        h
    }

    /// One file per icon, made once and reused; never through a linked icons folder; bounded.
    #[test]
    fn dock_icon_file_is_cached_per_icon_and_refuses_links() {
        let h = home("cache");
        let r = Counting(Cell::new(0), 0);
        let a = icon_file(&h, b"ico-a", &r).unwrap();
        assert_eq!(icon_file(&h, b"ico-a", &r).unwrap(), a);
        assert_eq!(r.0.get(), 1, "rendered once");
        let b = icon_file(&h, b"ico-b", &r).unwrap();
        assert_ne!(a, b);
        assert_eq!(std::fs::read(&a).unwrap(), b"icnsico-a");
        assert!(icon_file(&h, b"", &r).is_none(), "no icon");
        // too big a result is not written
        let big = Counting(Cell::new(0), 9 << 20);
        assert!(icon_file(&h, b"ico-c", &big).is_none());
        // no tmp left behind
        assert!(
            std::fs::read_dir(h.join("icons"))
                .unwrap()
                .flatten()
                .all(|e| !e.file_name().to_string_lossy().ends_with(".tmp"))
        );
        // a linked icons folder is refused
        let h2 = home("link");
        let elsewhere = home("elsewhere");
        std::os::unix::fs::symlink(&elsewhere, h2.join("icons")).unwrap();
        assert!(icon_file(&h2, b"ico-a", &r).is_none());
        assert_eq!(std::fs::read_dir(&elsewhere).unwrap().count(), 0);
        // the cache keeps a bounded number
        for i in 0..ICONS_KEPT + 5 {
            icon_file(&h, format!("ico-{i}").as_bytes(), &r).unwrap();
        }
        assert!(std::fs::read_dir(h.join("icons")).unwrap().count() <= ICONS_KEPT);
        // the dark variant of an icon is a file of its own, cached the same way
        struct Dark(Counting);
        impl DockIcons for Dark {
            fn icns(&self, ico: &[u8]) -> Option<Vec<u8>> {
                self.0.icns(ico)
            }
            fn variant(&self) -> &'static str {
                "dark"
            }
        }
        let dark = Dark(Counting(Cell::new(0), 0));
        let light = icon_file(&h, b"ico-z", &r).unwrap();
        let d = icon_file(&h, b"ico-z", &dark).unwrap();
        assert_ne!(light, d);
        assert_eq!(icon_file(&h, b"ico-z", &dark).unwrap(), d);
        assert_eq!(dark.0.0.get(), 1);
        // light and dark are capped apart: the full light cache leaves the dark one alone
        let darks = || {
            std::fs::read_dir(h.join("icons"))
                .unwrap()
                .flatten()
                .filter(|e| e.file_name().to_string_lossy().ends_with("-dark.icns"))
                .count()
        };
        assert_eq!(darks(), 1);
        for i in 0..ICONS_KEPT + 3 {
            icon_file(&h, format!("more-{i}").as_bytes(), &r).unwrap();
        }
        assert_eq!(darks(), 1);
        for d in [h, h2, elsewhere] {
            let _ = std::fs::remove_dir_all(d);
        }
    }

    /// What the presenter is told: the icon pair; for a corrupt icon (or none) with v2 the
    /// monogram and the later files; with v2 off, the v1 arguments only.
    #[test]
    fn the_presenter_gets_the_icon_pair_or_the_monogram() {
        use super::{ProgramIcns, icon_args};
        let h = home("args");
        let cases: std::collections::HashMap<_, _> = super::golden::cases().into_iter().collect();
        let later = (h.join("l.icns"), h.join("d.icns"));
        let (light, dark) = (
            ProgramIcns {
                dark: false,
                art: false,
            },
            ProgramIcns {
                dark: true,
                art: false,
            },
        );
        let strs = |v: Vec<std::ffi::OsString>| -> Vec<String> {
            v.into_iter()
                .map(|s| s.to_string_lossy().into_owned())
                .collect()
        };
        let good = strs(icon_args(
            &h,
            Some(&cases["png256-plus-small"]),
            true,
            Some(&later),
            &light,
            &dark,
        ));
        assert_eq!(good.len(), 4);
        assert_eq!(
            (good[0].as_str(), good[2].as_str()),
            ("--icon", "--icon-dark")
        );
        assert!(good[3].ends_with("-dark.icns"));
        let corrupt = strs(icon_args(
            &h,
            Some(&cases["corrupt-only"]),
            true,
            Some(&later),
            &light,
            &dark,
        ));
        assert_eq!(corrupt[0], "--monogram");
        assert_eq!(
            (corrupt[1].as_str(), corrupt[3].as_str()),
            ("--icon-later", "--icon-dark-later")
        );
        assert_eq!(
            strs(icon_args(&h, None, true, None, &light, &dark)),
            vec!["--monogram"]
        );
        // v2 off: v1's --icon only, and nothing for a corrupt icon
        let v1 = strs(icon_args(
            &h,
            Some(&cases["png256-plus-small"]),
            false,
            None,
            &light,
            &dark,
        ));
        assert_eq!((v1.len(), v1[0].as_str()), (2, "--icon"));
        assert!(icon_args(&h, Some(&cases["corrupt-only"]), false, None, &light, &dark).is_empty());
        let _ = std::fs::remove_dir_all(&h);
    }

    /// Art mode (the default; VMMATE_DOCK_ART=0 off) icons are files of their own, light and dark, never the
    /// classic ones, and pruned apart from them.
    #[test]
    fn art_icons_are_cached_apart() {
        use super::ProgramIcns;
        let h = home("art");
        let cases: std::collections::HashMap<_, _> = super::golden::cases().into_iter().collect();
        let ico = &cases["png256-plus-small"];
        let r = |dark, art| ProgramIcns { dark, art };
        let files: Vec<_> = [(false, false), (true, false), (false, true), (true, true)]
            .into_iter()
            .map(|(d, a)| icon_file(&h, ico, &r(d, a)).unwrap())
            .collect();
        for (i, f) in files.iter().enumerate() {
            assert!(
                files[i + 1..].iter().all(|g| g != f),
                "variants apart: {files:?}"
            );
        }
        assert!(files[2].to_string_lossy().ends_with("-art.icns"));
        assert!(files[3].to_string_lossy().ends_with("-artdark.icns"));
        assert_ne!(
            std::fs::read(&files[0]).unwrap(),
            std::fs::read(&files[2]).unwrap()
        );
        assert!(std::fs::read(&files[2]).unwrap().starts_with(b"icns"));
        let _ = std::fs::remove_dir_all(&h);
    }
}

#[cfg(test)]
mod program_icon_tests {
    use super::{icon_images, program_icns};

    fn glyph(px: u32) -> vmmate_dockicon::Image {
        let mut rgba = vec![0u8; (px * px * 4) as usize];
        let c = px as f32 / 2.0;
        for y in 0..px {
            for x in 0..px {
                let d = ((x as f32 + 0.5 - c).powi(2) + (y as f32 + 0.5 - c).powi(2)).sqrt();
                if d < c * 0.8 {
                    let o = (y * px + x) as usize * 4;
                    rgba[o..o + 4].copy_from_slice(&[30, 120, 220, 255]);
                }
            }
        }
        vmmate_dockicon::Image::from_rgba(px, px, rgba).unwrap()
    }

    /// An .ico with PNG entries of these sizes.
    fn ico(sizes: &[u32]) -> Vec<u8> {
        let pngs: Vec<Vec<u8>> = sizes
            .iter()
            .map(|&s| vmmate_dockicon::png(&glyph(s)).unwrap())
            .collect();
        let mut out = vec![0, 0, 1, 0];
        out.extend_from_slice(&(sizes.len() as u16).to_le_bytes());
        let mut off = 6 + 16 * sizes.len();
        for (s, p) in sizes.iter().zip(&pngs) {
            let b = if *s >= 256 { 0 } else { *s as u8 };
            out.extend_from_slice(&[b, b, 0, 0, 1, 0, 32, 0]);
            out.extend_from_slice(&(p.len() as u32).to_le_bytes());
            out.extend_from_slice(&(off as u32).to_le_bytes());
            off += p.len();
        }
        for p in &pngs {
            out.extend_from_slice(p);
        }
        out
    }

    fn png_width(png: &[u8]) -> u32 {
        assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));
        u32::from_be_bytes(png[16..20].try_into().unwrap())
    }

    /// rc12: the Dock icon's large sizes come from the program's 256 px
    /// image when its .ico has one (never a 32 px one scaled up), and the .icns carries every
    /// size up to 1024 px (512 pt @2x) at its own pixel size.
    #[test]
    fn dock_icon_large_sizes_use_the_256_px_entry() {
        let full = ico(&[32, 256, 16]);
        let imgs = icon_images(&full);
        assert_eq!(imgs.len(), 3);
        for px in [256, 512, 1024] {
            let (i, _, _) = vmmate_dockicon::choose(&imgs, px).unwrap();
            assert!(
                imgs[i].w() >= 256,
                "{px} px drawn from a {} px image",
                imgs[i].w()
            );
        }
        let icns = program_icns(&full).unwrap();
        assert_eq!(&icns[..4], b"icns");
        assert_eq!(
            u32::from_be_bytes(icns[4..8].try_into().unwrap()) as usize,
            icns.len()
        );
        let mut o = 8;
        let mut got = Vec::new();
        while o + 8 <= icns.len() {
            let ty: [u8; 4] = icns[o..o + 4].try_into().unwrap();
            let len = u32::from_be_bytes(icns[o + 4..o + 8].try_into().unwrap()) as usize;
            if let Some(&(_, px)) = vmmate_dockicon::ICNS_SIZES.iter().find(|(t, _)| **t == ty) {
                assert_eq!(
                    png_width(&icns[o + 8..o + len]),
                    px,
                    "{}",
                    String::from_utf8_lossy(&ty)
                );
                got.push(px);
            }
            o += len;
        }
        assert!(
            got.contains(&1024) && got.contains(&512) && got.contains(&256),
            "{got:?}"
        );
        // a 32 px-only icon still gets a full set (small glyph centred on the tile)
        assert!(program_icns(&ico(&[32])).is_some());
    }
}

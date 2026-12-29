//! Per-title profiles (docs/designs/no-bottles.md §3.2, DB `format` 2): declarative, typed data
//! that says how vmmate runs a program (renderer, D3D path, args, DLL choices, runtimes,
//! switches). No code, no environment variables, no URLs or hashes of things to fetch: every
//! value is one of a closed set the controller maps onto its own options.
//!
//! Forward compatibility (review Q1): a profile with an unknown field or a value outside an enum
//! is skipped and reported ([`Skipped`]); the rest of the DB still loads.

use serde::{Deserialize, Serialize};

/// Most profiles in one DB.
pub const MAX_PROFILES: usize = 20_000;
/// Most values per match key.
pub const MAX_MATCH_VALUES: usize = 32;
/// Most `dir_has` paths, and the longest one.
pub const MAX_DIR_HAS: usize = 8;
pub const MAX_DIR_HAS_BYTES: usize = 128;
/// Most argument tokens, and the longest one.
pub const MAX_ARGS: usize = 16;
pub const MAX_ARG_BYTES: usize = 128;
/// Most DLL rules.
pub const MAX_DLLS: usize = 32;
/// Most runtime ids and switches.
pub const MAX_RUNTIMES: usize = 16;
pub const MAX_SWITCHES: usize = 16;
const MAX_ID: usize = 96;
const MAX_TEXT: usize = 400;

/// A renderer choice for one Direct3D/DirectDraw layer: the controller's own enums
/// (`RunOptions` d3d11/d3d9/d3d8/ddraw), `auto` = the controller's default.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Renderer {
    #[default]
    Auto,
    Vmmate,
    Wine,
}

/// Direct3D 12: as [`Renderer`] plus `none` (no D3D12: the game falls back to D3D11/Vulkan).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum D3d12Choice {
    #[default]
    Auto,
    Vmmate,
    Wine,
    None,
}

/// MetalFX upscaling of a title (`VMMATE_UPSCALE`, vmmate-upscale's `profile::Mode`;
/// docs/designs/metalfx-upscale.md): the controller's default is none (off).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Upscale {
    Off,
    Spatial,
    Temporal,
}

impl Upscale {
    pub fn text(self) -> &'static str {
        match self {
            Upscale::Off => "off",
            Upscale::Spatial => "spatial",
            Upscale::Temporal => "temporal",
        }
    }
}

/// Performance mode of a title (`VMMATE_PERFMODE`, vmmate-upscale's `profile::PerfMode`;
/// docs/designs/perfmode.md): the game renders below the screen's size and is upscaled, and
/// every FPS of such a run is labelled; the controller's default is none (off). A controller
/// older than this key skips the whole profile carrying it (`Graphics` denies unknown fields).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PerfMode {
    Off,
    Spatial,
    Temporal,
    Interp,
}

impl PerfMode {
    pub fn text(self) -> &'static str {
        match self {
            PerfMode::Off => "off",
            PerfMode::Spatial => "spatial",
            PerfMode::Temporal => "temporal",
            PerfMode::Interp => "interp",
        }
    }
}

/// How a title's A8_UNORM textures are stored (`VMMATE_D3D_A8_R8`, vmmate-d3d format.rs):
/// `r8` stores them as R8_UNORM, so they take render targets, blending and typed UAVs (Metal's
/// A8Unorm is sampled only). Unset: the controller's default (the switch off, or the controller's
/// own environment). A controller older than this key skips the whole profile carrying it
/// (`Graphics` denies unknown fields; the rest of the DB still loads).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum D3dA8 {
    R8,
}

impl D3dA8 {
    pub fn text(self) -> &'static str {
        match self {
            D3dA8::R8 => "r8",
        }
    }
}

/// How a Present of another size than its window is scaled without MetalFX
/// (`VMMATE_PRESENT_FILTER`, vmmate-upscale's `profile::PresentFilter`;
/// docs/designs/display-modes.md): the controller's default is none (`auto`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PresentFilter {
    Auto,
    Nearest,
    Linear,
    Bicubic,
}

impl PresentFilter {
    pub fn text(self) -> &'static str {
        match self {
            PresentFilter::Auto => "auto",
            PresentFilter::Nearest => "nearest",
            PresentFilter::Linear => "linear",
            PresentFilter::Bicubic => "bicubic",
        }
    }
}

/// The render-size percentages an upscaling profile may give (`VMMATE_UPSCALE_SCALE`).
pub const UPSCALE_SCALES: std::ops::RangeInclusive<u8> = 50..=99;

/// A load order for one DLL (Wine's `DllOverrides` values). `disabled` = Wine's empty value.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum DllMode {
    #[serde(rename = "native,builtin")]
    NativeBuiltin,
    #[serde(rename = "builtin,native")]
    BuiltinNative,
    #[serde(rename = "native")]
    Native,
    #[serde(rename = "builtin")]
    Builtin,
    #[serde(rename = "disabled")]
    Disabled,
}

impl DllMode {
    /// The value Wine's loader reads (`WINEDLLOVERRIDES` letters or the registry string).
    pub fn wine_value(self) -> &'static str {
        match self {
            Self::NativeBuiltin => "native,builtin",
            Self::BuiltinNative => "builtin,native",
            Self::Native => "native",
            Self::Builtin => "builtin",
            Self::Disabled => "",
        }
    }
}

/// DLL names a profile may choose a load order for: proxies that mod loaders and overlays use,
/// and redistributable runtime DLLs. Never a core system DLL (ntdll, kernel32, user32, ...).
const DLL_EXACT: &[&str] = &[
    "dinput8",
    "dinput",
    "version",
    "winmm",
    "dsound",
    "winhttp",
    "d3d8",
    "d3d9",
    "d3d10",
    "d3d10_1",
    "d3d10core",
    "d3d11",
    "d3d12",
    "d3d12core",
    "dxgi",
    "ddraw",
    "dbghelp",
    "opengl32",
    "openal32",
    "physxloader",
    "nvapi",
    "nvapi64",
    "atiadlxx",
    "amd_ags_x64",
    "steam_api",
    "steam_api64",
    "mscoree",
];
const DLL_PREFIXES: &[&str] = &[
    "d3dx9_",
    "d3dx10_",
    "d3dx11_",
    "d3dcompiler_",
    "xinput",
    "xaudio2_",
    "x3daudio1_",
    "xapofx1_",
    "xactengine",
    "msvcp",
    "msvcr",
    "vcruntime",
    "vcomp",
    "concrt",
    "mfc",
    "binkw",
];

/// Whether a profile may name `dll` (lower case, no extension).
pub fn dll_allowed(dll: &str) -> bool {
    // Wine's own C runtimes: core DLLs the prefixes below would otherwise admit
    if matches!(dll, "msvcrt" | "msvcp_win" | "msvcrt20" | "msvcrt40") {
        return false;
    }
    let ok_chars = !dll.is_empty()
        && dll.len() <= 32
        && dll
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_');
    ok_chars
        && (DLL_EXACT.contains(&dll)
            || DLL_PREFIXES
                .iter()
                .any(|p| dll.len() > p.len() && dll.starts_with(p)))
}

/// System DLLs a profile may only turn off (`disabled`), never load another way. `uiribbon`:
/// Wine's Windows Ribbon Framework is a stub whose methods answer E_NOTIMPL, so a program that
/// builds its window on the ribbon raises "Not implemented" instead of taking the fallback it has
/// for a Windows without the ribbon (for example, classic menus and toolbars). Turned off, the
/// framework's class cannot be created and the program takes that fallback.
const DLL_DISABLE_ONLY: &[&str] = &["uiribbon"];

/// Whether a profile may give `dll` (lower case, no extension) the load order `mode`.
pub fn dll_rule_allowed(dll: &str, mode: DllMode) -> bool {
    dll_allowed(dll) || (mode == DllMode::Disabled && DLL_DISABLE_ONLY.contains(&dll))
}

/// One DLL choice.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DllRule {
    /// Lower case, without ".dll".
    pub name: String,
    pub mode: DllMode,
}

/// The Windows version a program is told.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WinVersion {
    Winxp,
    Win7,
    Win10,
}

/// The engine's synchronisation path (an escape hatch; msync stays the default).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncMode {
    Default,
    Server,
}

/// The Vulkan feature profile of a launch (`VMMATE_VK_FEATURES`, crates/vmmate-vkdrv; plan
/// docs/designs/gl43-plan.md §5.1a): which device features the interposer before MoltenVK reports.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum VkFeatures {
    /// geometryShader, logicOp and VK_EXT_provoking_vertex (Blender 5.2's device check).
    Blender,
    /// geometryShader alone (Blender 5.3's).
    Geometry,
}

impl VkFeatures {
    /// The `VMMATE_VK_FEATURES` word.
    pub fn text(self) -> &'static str {
        match self {
            VkFeatures::Blender => "blender",
            VkFeatures::Geometry => "geometry",
        }
    }
}

/// A title's DPI on a Retina screen shown at its pixel size (switch `screen_dpi:<word>`, read
/// with the controller's `VMMATE_RETINA_96DPI=1`): `pixels` reports 96 DPI so a DPI-unaware window
/// gets the pixel size it asks for (a game), `scaled` keeps 192 DPI (readable text).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ScreenDpi {
    Pixels,
    Scaled,
}

impl ScreenDpi {
    /// The `screen_dpi` word.
    pub fn text(self) -> &'static str {
        match self {
            ScreenDpi::Pixels => "pixels",
            ScreenDpi::Scaled => "scaled",
        }
    }
}

/// A title's desktop on a Retina screen (switch `desktop_scale:<word>`, read with the controller's
/// `VMMATE_DESKTOP_SCALE`; runtime.rs `point_desktop`): `point` gives a Direct3D title the
/// screen at one Windows pixel per Mac point (1710x1107 on a 13" Air), so
/// a game that takes the desktop size renders a quarter of the pixels; `pixel` keeps the screen at
/// its pixel size (3420x2214, today's default).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DesktopScale {
    Point,
    Pixel,
}

impl DesktopScale {
    /// The `desktop_scale` word.
    pub fn text(self) -> &'static str {
        match self {
            DesktopScale::Point => "point",
            DesktopScale::Pixel => "pixel",
        }
    }
}

/// A switch: the closed set compiled into this build (§3.2). A switch this build does not know
/// is ignored and reported, never an error.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub enum Switch {
    WindowsVersion(WinVersion),
    Locale(String),
    CpuCount(u8),
    LargeAddressAware,
    Hud,
    FpsCap(u16),
    Sync(SyncMode),
    VkFeatures(VkFeatures),
    /// Bypass the `vmmate-vkdrv` interposer for this title (no default layer and no
    /// `vk_features`; runtime.rs `apply_vk_features_under`).
    VkLayerOff,
    /// macOS Game Mode for this title (docs/designs/gm1-game-mode.md): reported, not
    /// applied, until its A/B passes (the controller's switch is `VMMATE_GAMEMODE=1`).
    GameMode,
    /// Full IEEE shader math for a title that needs NaN from its shaders' own arithmetic
    /// (`VMMATE_MATH_SAFE=1` for the launch; vmmate-metal math_safe).
    MathSafe,
    /// Tell this title that desktop composition is off (`VMMATE_DWM=0` for the launch, engine
    /// patch 0280): Wine's dwmapi has no glass frame to fill, so a title that leaves its title
    /// bar to DWM shows it black; with composition off it draws a title bar of its own.
    DwmOff,
    /// Give this title its window placement relative to the work area, as Windows does
    /// (`VMMATE_PLACEMENT=work` for the launch, engine patch 0285): Wine gives screen
    /// coordinates, which differ below the Mac's menu bar.
    PlacementWork,
    /// The title's DPI on a pixel-size Retina screen ([`ScreenDpi`]; runtime.rs
    /// `retina_pixel_dpi`), for the exceptions to the controller's rule (vmmate's Direct3D
    /// imported: pixels).
    ScreenDpi(ScreenDpi),
    /// The title's desktop size on a Retina screen ([`DesktopScale`]; runtime.rs
    /// `point_desktop`).
    DesktopScale(DesktopScale),
}

impl Switch {
    /// Parse `name[:value]`. `None`: not a switch this build knows.
    pub fn parse(s: &str) -> Option<Switch> {
        let (k, v) = match s.split_once(':') {
            Some((k, v)) => (k, Some(v)),
            None => (s, None),
        };
        Some(match (k, v) {
            ("windows_version", Some("winxp")) => Switch::WindowsVersion(WinVersion::Winxp),
            ("windows_version", Some("win7")) => Switch::WindowsVersion(WinVersion::Win7),
            ("windows_version", Some("win10")) => Switch::WindowsVersion(WinVersion::Win10),
            ("locale", Some(l)) if bcp47(l) => Switch::Locale(l.to_string()),
            ("cpu_count", Some(n)) => match n.parse::<u8>() {
                Ok(n @ 1..=64) => Switch::CpuCount(n),
                _ => return None,
            },
            ("large_address_aware", None) => Switch::LargeAddressAware,
            ("hud", None) => Switch::Hud,
            ("gamemode", None) => Switch::GameMode,
            ("math_safe", None) => Switch::MathSafe,
            ("screen_dpi", Some("pixels")) => Switch::ScreenDpi(ScreenDpi::Pixels),
            ("screen_dpi", Some("scaled")) => Switch::ScreenDpi(ScreenDpi::Scaled),
            ("desktop_scale", Some("point")) => Switch::DesktopScale(DesktopScale::Point),
            ("desktop_scale", Some("pixel")) => Switch::DesktopScale(DesktopScale::Pixel),
            ("fps_cap", Some(n)) => match n.parse::<u16>() {
                Ok(n @ 1..=1000) => Switch::FpsCap(n),
                _ => return None,
            },
            ("sync", Some("default")) => Switch::Sync(SyncMode::Default),
            ("sync", Some("server")) => Switch::Sync(SyncMode::Server),
            ("vk_features", Some("blender")) => Switch::VkFeatures(VkFeatures::Blender),
            ("vk_features", Some("geometry")) => Switch::VkFeatures(VkFeatures::Geometry),
            ("vk_layer", Some("off")) => Switch::VkLayerOff,
            ("dwm", Some("off")) => Switch::DwmOff,
            ("placement", Some("work")) => Switch::PlacementWork,
            _ => return None,
        })
    }

    /// The switch's kind: a higher layer's switch of the same kind replaces a lower one's.
    pub fn kind(&self) -> &'static str {
        match self {
            Switch::WindowsVersion(_) => "windows_version",
            Switch::Locale(_) => "locale",
            Switch::CpuCount(_) => "cpu_count",
            Switch::LargeAddressAware => "large_address_aware",
            Switch::Hud => "hud",
            Switch::FpsCap(_) => "fps_cap",
            Switch::Sync(_) => "sync",
            Switch::VkFeatures(_) => "vk_features",
            Switch::VkLayerOff => "vk_layer",
            Switch::DwmOff => "dwm",
            Switch::PlacementWork => "placement",
            Switch::GameMode => "gamemode",
            Switch::MathSafe => "math_safe",
            Switch::ScreenDpi(_) => "screen_dpi",
            Switch::DesktopScale(_) => "desktop_scale",
        }
    }

    /// Back to its `name[:value]` text.
    pub fn text(&self) -> String {
        match self {
            Switch::WindowsVersion(v) => format!(
                "windows_version:{}",
                match v {
                    WinVersion::Winxp => "winxp",
                    WinVersion::Win7 => "win7",
                    WinVersion::Win10 => "win10",
                }
            ),
            Switch::Locale(l) => format!("locale:{l}"),
            Switch::CpuCount(n) => format!("cpu_count:{n}"),
            Switch::LargeAddressAware => "large_address_aware".into(),
            Switch::Hud => "hud".into(),
            Switch::FpsCap(n) => format!("fps_cap:{n}"),
            Switch::Sync(SyncMode::Default) => "sync:default".into(),
            Switch::Sync(SyncMode::Server) => "sync:server".into(),
            Switch::VkFeatures(v) => format!("vk_features:{}", v.text()),
            Switch::VkLayerOff => "vk_layer:off".into(),
            Switch::DwmOff => "dwm:off".into(),
            Switch::PlacementWork => "placement:work".into(),
            Switch::GameMode => "gamemode".into(),
            Switch::MathSafe => "math_safe".into(),
            Switch::ScreenDpi(d) => format!("screen_dpi:{}", d.text()),
            Switch::DesktopScale(d) => format!("desktop_scale:{}", d.text()),
        }
    }
}

impl TryFrom<String> for Switch {
    type Error = String;
    fn try_from(s: String) -> Result<Self, String> {
        Switch::parse(&s).ok_or_else(|| format!("unknown switch {s:?}"))
    }
}

impl From<Switch> for String {
    fn from(s: Switch) -> String {
        s.text()
    }
}

/// A BCP 47 tag shape: letters, digits and '-', 2..=35 bytes, starting with a letter.
fn bcp47(s: &str) -> bool {
    (2..=35).contains(&s.len())
        && s.as_bytes()[0].is_ascii_alphabetic()
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// What a profile matches on. Every given key must hold.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Match {
    /// Program file names, lower case.
    #[serde(default)]
    pub exe: Vec<String>,
    /// Version-resource ProductName (compared normalised: case and spacing).
    #[serde(default)]
    pub product: Option<String>,
    #[serde(default)]
    pub company: Option<String>,
    /// FileVersion range, e.g. ">=1.0, <2.0".
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub steam_appid: Vec<u64>,
    #[serde(default)]
    pub gog_id: Vec<u64>,
    /// Epic AppName (from the game's `.egstore` manifest).
    #[serde(default)]
    pub epic: Vec<String>,
    /// Paths relative to the exe's folder that must exist ('/' separated, no "..").
    #[serde(default)]
    pub dir_has: Vec<String>,
    /// Exact builds (lower-case hex).
    #[serde(default)]
    pub sha256: Vec<String>,
    /// Engine family (engine profiles only): "unity", "unreal", "source1", ...
    #[serde(default)]
    pub engine_family: Option<String>,
}

/// The graphics choices.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Graphics {
    #[serde(default)]
    pub d3d11: Renderer,
    #[serde(default)]
    pub d3d12: D3d12Choice,
    #[serde(default)]
    pub d3d9: Renderer,
    #[serde(default)]
    pub d3d8: Renderer,
    #[serde(default)]
    pub ddraw: Renderer,
    /// The x64 Direct3D face (true: ARM64EC, false: x86-64); null = the controller's default.
    #[serde(default)]
    pub d3d_ec: Option<bool>,
    /// MetalFX upscaling (= today's apps/compat/upscale.json `upscale`); null = off.
    #[serde(default)]
    pub upscale: Option<Upscale>,
    /// Render-size percentage of the upscaling ([`UPSCALE_SCALES`]; upscale.json `scale`).
    #[serde(default)]
    pub upscale_scale: Option<u8>,
    /// Performance mode (upscaled; every FPS of such a run is labelled); null = off.
    #[serde(default)]
    pub perfmode: Option<PerfMode>,
    /// Present scaling filter (upscale.json `filter`); null = `auto`.
    #[serde(default)]
    pub present_filter: Option<PresentFilter>,
    /// A8_UNORM textures stored as R8 for this title (d3d.json `d3d_a8`); null = the
    /// controller's default.
    #[serde(default)]
    pub d3d_a8: Option<D3dA8>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Args {
    #[serde(default)]
    pub append: Vec<String>,
}

/// One profile as written in the DB (`profiles` array).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Profile {
    /// "title:<slug>" or "engine:<family>".
    pub id: String,
    /// The DB entry (verdict) this title profile belongs to, if any.
    #[serde(default)]
    pub entry: Option<String>,
    /// One profile whose fields this one starts from (depth 1).
    #[serde(default)]
    pub inherits: Option<String>,
    #[serde(default, rename = "match")]
    pub matches: Match,
    /// Engine build numbers the profile applies to (">=31", ">=31, <40", "31").
    #[serde(default)]
    pub engines: Option<String>,
    /// A store launcher (Steam, Battle.net, ...): its children choose their own DLLs.
    #[serde(default)]
    pub launcher: Option<bool>,
    #[serde(default)]
    pub graphics: Option<Graphics>,
    #[serde(default)]
    pub args: Option<Args>,
    #[serde(default)]
    pub dll: Vec<DllRule>,
    /// Mod-loader / proxy-DLL detection (default on).
    #[serde(default)]
    pub mod_loaders: Option<bool>,
    /// Runtime ids of the controller's dependency catalogue.
    #[serde(default)]
    pub runtimes: Vec<String>,
    /// `name[:value]` texts; parsed into [`Switch`] (unknown ones are reported).
    #[serde(default)]
    pub switches: Vec<String>,
    #[serde(default)]
    pub why: Option<String>,
    #[serde(default)]
    pub evidence: Option<String>,
    /// Review date (the build gate warns after it); not used at run time.
    #[serde(default)]
    pub expires: Option<String>,
    /// The oldest app build (`CFBundleVersion`, YYYYMMDDHHMM) whose controller reads every key of
    /// this profile, written by scripts/build-compatdb.py from its `KEY_SINCE` registry. Read from
    /// the raw value before this strict parse: a DB update's profile above the running app's
    /// build is skipped, whatever keys it carries ([`parse_all`]).
    #[serde(default)]
    pub min_app_build: Option<u64>,
    /// The keys that raised `min_app_build` (informative: named in the skip).
    #[serde(default)]
    pub keys: Vec<String>,
}

impl Profile {
    pub fn is_engine(&self) -> bool {
        self.id.starts_with("engine:")
    }
}

/// A profile left out of the DB, and why.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Skipped {
    pub id: String,
    pub reason: String,
    /// Set when the profile is for a newer app build (its `min_app_build`): not unreadable,
    /// only not for this build.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub needs_app_build: Option<u64>,
}

/// How a DB update's profiles are read: gated by the running app's build, without `args`,
/// and with the built-in DB's profile answering for one that is for a newer build.
pub(crate) struct Update<'a> {
    /// `CFBundleVersion` of the running app; 0 (a development build) applies every profile.
    pub app_build: u64,
    pub built_in: &'a [Profile],
}

/// Most `keys` named in a skip, and the longest one.
const MAX_SKIP_KEYS: usize = 8;
const MAX_KEY: usize = 64;

/// The build a raw profile needs when it is above `app_build` (0: none is).
fn needs_build(v: &serde_json::Value, app_build: u64) -> Option<u64> {
    let need = v.get("min_app_build")?.as_u64()?;
    (app_build != 0 && need > app_build).then_some(need)
}

/// "needs app build N (keys: a, b)": the skip's reason, with the raw profile's `keys` clipped.
fn needs_reason(v: &serde_json::Value, need: u64) -> String {
    let keys: Vec<String> = v
        .get("keys")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(serde_json::Value::as_str)
        .take(MAX_SKIP_KEYS)
        .map(|k| {
            k.chars()
                .filter(|c| !c.is_control())
                .take(MAX_KEY)
                .collect()
        })
        .collect();
    if keys.is_empty() {
        format!("needs app build {need}")
    } else {
        format!("needs app build {need} (keys: {})", keys.join(", "))
    }
}

pub(crate) fn slug_ok(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= MAX_ID
        && s.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_' | b'.' | b':')
        })
}

fn file_name_ok(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && !s.contains(['/', '\\', '\0', ':'])
        && s != "."
        && s != ".."
        && s.chars().all(|c| !c.is_control())
}

/// A relative path below the exe's folder: '/' separated, no "..", ".", empty or absolute parts.
pub fn rel_path_ok(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= MAX_DIR_HAS_BYTES
        && !s.starts_with('/')
        && !s.contains(['\\', '\0', ':'])
        && s.split('/')
            .all(|c| !c.is_empty() && c != "." && c != ".." && c.chars().all(|c| !c.is_control()))
}

/// Flag words (a flag's name split at '-' and '_') that start another program or run code:
/// Chromium/CEF/Electron launcher and subprocess options, engine console exec. Whole words
/// only, so `-nolauncher` and `-skiplauncher` stay allowed.
const DENIED_ARG_WORDS: &[&str] = &[
    "launcher",
    "subprocess",
    "exec",
    "execcmds",
    "inspect",
    "preload",
    "plugin",
    "plugins",
    "script",
    "command",
    "sandbox",
    "prefix",
    "extension",
];

/// Flag name parts denied anywhere in the name.
const DENIED_ARG_PARTS: &[&str] = &[
    "cmd-prefix",
    "subprocess-path",
    "remote-debugging",
    "load-extension",
    "js-flags",
    "register-pepper",
];

/// A command-line token: printable, no NUL or newline, bounded (a person's own records).
pub fn arg_token_ok(s: &str) -> bool {
    !s.is_empty() && s.len() <= MAX_ARG_BYTES && s.chars().all(|c| !c.is_control())
}

/// A DB profile's argument: [`arg_token_ok`] and no flag of the denied families
/// ([`DENIED_ARG_WORDS`], [`DENIED_ARG_PARTS`]).
pub fn arg_ok(s: &str) -> bool {
    if !arg_token_ok(s) {
        return false;
    }
    let l = s.to_ascii_lowercase();
    let name = l.trim_start_matches(['-', '+', '/']);
    let name = name.split(['=', ':']).next().unwrap_or(name);
    !DENIED_ARG_PARTS.iter().any(|d| name.contains(d))
        && !name
            .split(['-', '_'])
            .any(|w| DENIED_ARG_WORDS.contains(&w))
}

/// Check one profile's values (the shape is serde's). Lower-cases file names.
pub(crate) fn check(p: &mut Profile) -> Result<(), String> {
    if !slug_ok(&p.id) || !(p.id.starts_with("title:") || p.id.starts_with("engine:")) {
        return Err("id: \"title:<slug>\" or \"engine:<family>\"".into());
    }
    if let Some(i) = &p.inherits
        && (!slug_ok(i) || i == &p.id)
    {
        return Err("inherits".into());
    }
    if let Some(e) = &p.entry
        && (e.is_empty() || e.len() > MAX_ID)
    {
        return Err("entry".into());
    }
    let m = &mut p.matches;
    if m.exe.len() > MAX_MATCH_VALUES
        || m.steam_appid.len() > MAX_MATCH_VALUES
        || m.gog_id.len() > MAX_MATCH_VALUES
        || m.epic.len() > MAX_MATCH_VALUES
        || m.sha256.len() > MAX_MATCH_VALUES
        || m.dir_has.len() > MAX_DIR_HAS
    {
        return Err("match: too many values".into());
    }
    for e in &mut m.exe {
        *e = e.to_lowercase();
        if !file_name_ok(e) {
            return Err(format!("match.exe {e:?}"));
        }
    }
    for s in &mut m.sha256 {
        *s = s.to_ascii_lowercase();
        if s.len() != 64 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err("match.sha256".into());
        }
    }
    if m.epic.iter().any(|e| e.is_empty() || e.len() > 128) {
        return Err("match.epic".into());
    }
    if !m.dir_has.iter().all(|d| rel_path_ok(d)) {
        return Err("match.dir_has: relative paths without \"..\", at most 128 bytes".into());
    }
    for t in [&m.product, &m.company].into_iter().flatten() {
        if t.is_empty() || t.len() > MAX_TEXT {
            return Err("match.product/company".into());
        }
    }
    if let Some(v) = &m.version
        && Range::parse(v).is_none()
    {
        return Err(format!("match.version {v:?}"));
    }
    if let Some(f) = &m.engine_family
        && (!slug_ok(f) || f.contains(':'))
    {
        return Err("match.engine_family".into());
    }
    if p.id.starts_with("engine:") {
        let fam = p.id.trim_start_matches("engine:");
        if m.engine_family.as_deref() != Some(fam) || has_title_keys(m) {
            return Err("an engine profile matches only its own engine_family".into());
        }
    } else {
        if m.engine_family.is_some() {
            return Err("match.engine_family is for engine profiles".into());
        }
        if !has_title_keys(m) {
            return Err("match: no identifying key (exe, product, a store id or sha256)".into());
        }
        // a generic exe name never identifies a title by itself or with weak facts only
        // (company, version, dir_has): willrun's no-guess rule
        let strong = m.product.is_some()
            || !m.steam_appid.is_empty()
            || !m.gog_id.is_empty()
            || !m.epic.is_empty()
            || !m.sha256.is_empty();
        if !strong && m.exe.iter().any(|e| crate::predict::generic(e)) {
            return Err("match: a generic exe name needs product, a store id or sha256".into());
        }
    }
    if let Some(e) = &p.engines
        && Range::parse(e).is_none_or(|r| r.has_dots())
    {
        return Err(format!("engines {e:?}"));
    }
    if let Some(a) = &p.args
        && (a.append.len() > MAX_ARGS || !a.append.iter().all(|t| arg_ok(t)))
    {
        return Err("args.append: at most 16 printable tokens of 128 bytes".into());
    }
    if let Some(s) = p.graphics.as_ref().and_then(|g| g.upscale_scale)
        && !UPSCALE_SCALES.contains(&s)
    {
        return Err(format!("graphics.upscale_scale {s}: 50-99"));
    }
    if p.dll.len() > MAX_DLLS {
        return Err("dll: too many".into());
    }
    for d in &mut p.dll {
        d.name = d.name.to_ascii_lowercase();
        if let Some(n) = d.name.strip_suffix(".dll") {
            d.name = n.to_string();
        }
        if !dll_rule_allowed(&d.name, d.mode) {
            return Err(format!("dll {:?} is not one a profile may choose", d.name));
        }
    }
    if p.runtimes.len() > MAX_RUNTIMES || !p.runtimes.iter().all(|r| slug_ok(r) && !r.contains(':'))
    {
        return Err("runtimes".into());
    }
    if p.switches.len() > MAX_SWITCHES || p.switches.iter().any(|s| s.is_empty() || s.len() > 64) {
        return Err("switches".into());
    }
    if p.keys.len() > MAX_SWITCHES || p.keys.iter().any(|k| k.is_empty() || k.len() > MAX_KEY) {
        return Err("keys".into());
    }
    for t in [&mut p.why, &mut p.evidence, &mut p.expires]
        .into_iter()
        .flatten()
    {
        if t.len() > MAX_TEXT {
            let mut n = MAX_TEXT;
            while !t.is_char_boundary(n) {
                n -= 1;
            }
            t.truncate(n);
        }
    }
    Ok(())
}

/// An identifying key: company, version and dir_has only narrow one (alone they would match
/// every program with a version resource or that folder).
fn has_title_keys(m: &Match) -> bool {
    !m.exe.is_empty()
        || m.product.is_some()
        || !m.steam_appid.is_empty()
        || !m.gog_id.is_empty()
        || !m.epic.is_empty()
        || !m.sha256.is_empty()
}

/// A version range: comparators joined by ',' (all must hold): ">=1.2", "<2", "=3.1", "3.1".
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Range(Vec<(Op, Vec<u64>)>);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Op {
    Ge,
    Gt,
    Le,
    Lt,
    Eq,
}

/// Dotted numbers ("1.2.3"); at most 4 parts.
pub fn parse_version(s: &str) -> Option<Vec<u64>> {
    let s = s.trim();
    // version resources often say "1, 2, 3, 4" or "1.0.3 (build 7)"
    let head: String = s
        .chars()
        .take_while(|c| c.is_ascii_digit() || matches!(c, '.' | ',' | ' '))
        .collect();
    let parts: Vec<&str> = head
        .split(['.', ','])
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .collect();
    if parts.is_empty() || parts.len() > 4 {
        return None;
    }
    parts.iter().map(|p| p.parse().ok()).collect()
}

fn cmp(a: &[u64], b: &[u64]) -> std::cmp::Ordering {
    let n = a.len().max(b.len());
    for i in 0..n {
        let (x, y) = (
            a.get(i).copied().unwrap_or(0),
            b.get(i).copied().unwrap_or(0),
        );
        if x != y {
            return x.cmp(&y);
        }
    }
    std::cmp::Ordering::Equal
}

impl Range {
    pub fn parse(s: &str) -> Option<Range> {
        if s.len() > 64 {
            return None;
        }
        let mut v = vec![];
        for c in s.split(',') {
            let c = c.trim();
            let (op, rest) = if let Some(r) = c.strip_prefix(">=") {
                (Op::Ge, r)
            } else if let Some(r) = c.strip_prefix("<=") {
                (Op::Le, r)
            } else if let Some(r) = c.strip_prefix('>') {
                (Op::Gt, r)
            } else if let Some(r) = c.strip_prefix('<') {
                (Op::Lt, r)
            } else if let Some(r) = c.strip_prefix('=') {
                (Op::Eq, r)
            } else {
                (Op::Eq, c)
            };
            let rest = rest.trim();
            if rest.is_empty() || !rest.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
                return None;
            }
            v.push((op, parse_version(rest)?));
        }
        (!v.is_empty() && v.len() <= 4).then_some(Range(v))
    }

    fn has_dots(&self) -> bool {
        self.0.iter().any(|(_, v)| v.len() > 1)
    }

    pub fn contains(&self, v: &[u64]) -> bool {
        use std::cmp::Ordering::*;
        self.0.iter().all(|(op, w)| {
            let o = cmp(v, w);
            match op {
                Op::Ge => o != Less,
                Op::Gt => o == Greater,
                Op::Le => o != Greater,
                Op::Lt => o == Less,
                // "=1.2" is the 1.2 series: 1.2, 1.2.0.5, 1.2.3 (a prefix match on w's parts)
                Op::Eq => (v.len() >= w.len() && v[..w.len()] == w[..]) || o == Equal,
            }
        })
    }

    /// Whether an engine build is in range. Build 0 (no `BUILD` file) is in no range.
    pub fn has_build(&self, build: u64) -> bool {
        build != 0 && self.contains(&[build])
    }
}

/// Parse the DB's `profiles` array value by value: a profile that does not parse or check is
/// skipped (with its id when it has one), the rest are kept. `inherits` is then checked: it must
/// name a kept profile that inherits nothing itself (depth 1, so no cycles).
/// Parse the DB's profiles one by one. `update`: the DB is a downloaded update, not the one
/// built into the app (that one is compiled with its controller and never gated). Its profile
/// whose `min_app_build` is above the app's build is skipped as "needs app build N", before
/// the strict parse, so its unknown keys never count as unreadable; the built-in profile with
/// the same id, if any, answers in its place (an older app keeps what it had, as with the
/// envelope's `min_app_build` for the whole DB), unless it inherits: its parent would be the
/// update's, which the built-in profile was never written against. Its other profiles lose their `args`.
pub(crate) fn parse_all(
    values: Vec<serde_json::Value>,
    update: Option<&Update>,
) -> (Vec<Profile>, Vec<Skipped>) {
    let mut kept: Vec<Profile> = vec![];
    let mut ids = std::collections::HashSet::new();
    let mut skipped = vec![];
    let skip = |id, reason| Skipped {
        id,
        reason,
        needs_app_build: None,
    };
    for v in values.into_iter().take(MAX_PROFILES) {
        let id = v
            .get("id")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("?")
            .chars()
            .take(MAX_ID)
            .collect::<String>();
        if let Some(u) = update
            && let Some(need) = needs_build(&v, u.app_build)
        {
            let mut reason = needs_reason(&v, need);
            if let Some(b) = u.built_in.iter().find(|b| b.id == id)
                && b.inherits.is_none()
                && ids.insert(id.clone())
            {
                kept.push(b.clone());
                reason.push_str("; the built-in profile answers");
            }
            skipped.push(Skipped {
                id,
                reason,
                needs_app_build: Some(need),
            });
            continue;
        }
        match serde_json::from_value::<Profile>(v) {
            Ok(mut p) => match check(&mut p) {
                Ok(()) if !ids.insert(p.id.clone()) => {
                    skipped.push(skip(id, "duplicate id".into()))
                }
                Ok(()) => {
                    if update.is_some() {
                        p.args = None;
                    }
                    kept.push(p)
                }
                Err(reason) => skipped.push(skip(id, reason)),
            },
            Err(e) => skipped.push(skip(id, e.to_string().chars().take(200).collect())),
        }
    }
    let parents: std::collections::HashMap<String, Option<String>> = kept
        .iter()
        .map(|p| (p.id.clone(), p.inherits.clone()))
        .collect();
    kept.retain(|p| {
        let Some(i) = &p.inherits else { return true };
        let ok = matches!(parents.get(i), Some(None));
        if !ok {
            skipped.push(skip(
                p.id.clone(),
                format!("inherits {i:?}: not a profile that inherits nothing"),
            ));
        }
        ok
    });
    (kept, skipped)
}
